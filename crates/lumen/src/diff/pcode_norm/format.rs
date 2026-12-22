//! ABC pool entry formatting shared by p-code rendering and script indexing.
//!
//! These functions render names, constant values, and method signatures without depending on
//! `diff::index`; `pcode_norm` owns them so its method identities can call `method_signature`
//! without a module cycle. The script index imports the same rendering, keeping one source of
//! truth for the text and the canonical form.

use crate::diff::names::{ecma_number, escape_pcode, ns_kind_name, NameCache};
use crate::abc::{Abc, ValueKind};

use super::string_text;

pub(in crate::diff) fn name(abc: &Abc, names: &NameCache, index: usize, strict: bool) -> String {
    if index == 0 {
        "*".into()
    } else {
        names.multiname(abc, index, !strict)
    }
}

pub(in crate::diff) fn value(
    abc: &Abc,
    names: &NameCache,
    value: &ValueKind,
    strict: bool,
) -> String {
    let missing = || format!("UnknownDefault(0x{:02x}, {})", value.kind, value.index);
    match value.kind {
        0x01 => Some(format!("Utf8({})", string_text(abc, value.index))),
        0x03 if value.index != 0 && value.index >= abc.constants.ints.len() => Some(missing()),
        0x04 if value.index != 0 && value.index >= abc.constants.uints.len() => Some(missing()),
        0x06 if value.index != 0 && value.index >= abc.constants.doubles.len() => Some(missing()),
        0x02 if abc.minor < 17 && value.index != 0 && value.index >= abc.constants.floats.len() => {
            Some(missing())
        }
        0x02 if abc.minor >= 17 && value.index != 0 && value.index >= abc.constants.decimals.len() => Some(missing()),
        0x05 | 0x08 | 0x16..=0x1a
            if value.index != 0 && value.index >= abc.constants.namespaces.len() =>
        {
            Some(missing())
        }
        0x06 => abc.constants.doubles.get(value.index).map(|n| {
            if !strict && n.is_nan() {
                "double(nan)".to_string()
            } else {
                format!("double({:016x})", n.to_bits())
            }
        }),
        0x02 if abc.minor >= 17 => abc
            .constants
            .decimals
            .get(value.index)
            .map(|n| format!("decimal({n:02x?})")),
        0x02 => abc.constants.floats.get(value.index).map(|n| {
            if !strict && n.is_nan() {
                "float(nan)".to_string()
            } else {
                format!("float({:08x})", n.to_bits())
            }
        }),
        0x05 | 0x08 | 0x16..=0x1a => Some(format!(
            "{}({})",
            crate::diff::names::ns_kind_name(value.kind),
            names.ns(value.index)
        )),
        _ => None,
    }
    .unwrap_or_else(|| match value.kind {
        0x01 => format!("Utf8(\"{}\")", escape_pcode(abc.str(value.index))),
        0x03 => format!("Integer({})", abc.constants.ints.get(value.index).copied().unwrap_or(0)),
        0x04 => format!("UInteger({})", abc.constants.uints.get(value.index).copied().unwrap_or(0)),
        0x06 => format!(
            "Double({})",
            ecma_number(abc.constants.doubles.get(value.index).copied().unwrap_or(f64::NAN))
        ),
        0x02 if abc.minor >= 17 => format!("Decimal({})", value.index),
        0x02 => format!(
            "Float({})",
            ecma_number(abc.constants.floats.get(value.index).copied().unwrap_or(f32::NAN) as f64)
        ),
        0x0b => "True()".into(),
        0x0a => "False()".into(),
        0x0c => "Null()".into(),
        0x00 => "Undefined()".into(),
        0x05 | 0x08 | 0x16..=0x1a => {
            format!("{}({})", ns_kind_name(value.kind), names.ns_cow(value.index))
        }
        _ => format!("unknown(0x{:02x}, {})", value.kind, value.index),
    })
}

pub(in crate::diff) fn method_signature(
    abc: &Abc,
    names: &NameCache,
    method: usize,
    strict: bool,
) -> String {
    let Some(m) = abc.methods.get(method) else {
        return "<missing method>".into();
    };
    let optional_start = m.param_types.len().saturating_sub(m.optional.len());
    let parameters = m
        .param_types
        .iter()
        .enumerate()
        .map(|(i, &index)| {
            let mut parameter = name(abc, names, index, strict);
            if let Some(&n) = m
                .param_names
                .get(i)
                .filter(|&&n| n != 0 && (strict || abc.constants.string(n) != Some("")))
            {
                parameter = format!("{}: {parameter}", string_text(abc, n));
            }
            if let Some(default) = i
                .checked_sub(optional_start)
                .and_then(|offset| m.optional.get(offset))
            {
                parameter.push_str(&format!(" = {}", value(abc, names, default, strict)));
            }
            parameter
        })
        .collect::<Vec<_>>()
        .join(", ");
    let omit_name = m.name == 0 || (!strict && abc.constants.string(m.name) == Some(""));
    let mname = if omit_name {
        String::new()
    } else {
        format!("{} ", string_text(abc, m.name))
    };
    format!(
        "{mname}({parameters}) -> {} [flags {:02x}]",
        name(abc, names, m.return_type, strict),
        m.flags
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_decimal_default_stays_visible() {
        let mut abc = Abc::empty();
        abc.minor = 17;
        let names = abc.build_name_cache(false);
        let missing = ValueKind { kind: 0x02, index: 1 };
        assert_eq!(value(&abc, &names, &missing, true), "UnknownDefault(0x02, 1)");
        assert_eq!(value(&abc, &names, &ValueKind { kind: 0x02, index: 0 }, false), "Decimal(0)");

        abc.constants.decimals = vec![[0; 16], [1; 16]];
        for strict in [false, true] {
            assert_eq!(value(&abc, &names, &ValueKind { kind: 0x02, index: 1 }, strict), format!("decimal({:02x?})", [1; 16]));
        }
    }

    #[test]
    fn empty_method_name_matches_absent_only_when_non_strict() {
        let mut abc = Abc::empty();
        abc.constants.strings = vec![String::new(), String::new(), "named".to_owned()];
        abc.methods = vec![
            crate::abc::MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 0,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            },
            crate::abc::MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 1,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            },
            crate::abc::MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 2,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            },
            crate::abc::MethodInfo {
                param_types: vec![],
                return_type: 0,
                name: 99,
                flags: 0,
                optional: vec![],
                param_names: vec![],
            },
        ];
        let names = abc.build_name_cache(true);

        // Non-strict treats empty-string pool entries as absent, while preserving real names and OOB indices.
        assert_eq!(
            method_signature(&abc, &names, 0, false),
            "() -> * [flags 00]"
        );
        assert_eq!(
            method_signature(&abc, &names, 1, false),
            method_signature(&abc, &names, 0, false)
        );
        assert_eq!(
            method_signature(&abc, &names, 2, false),
            "\"named\" () -> * [flags 00]"
        );
        assert_eq!(
            method_signature(&abc, &names, 3, false),
            "UnknownString(99) () -> * [flags 00]"
        );

        // Strict keeps absent (0) and empty-string ("") distinguishable.
        assert_eq!(
            method_signature(&abc, &names, 0, true),
            "() -> * [flags 00]"
        );
        assert_eq!(
            method_signature(&abc, &names, 1, true),
            "\"\" () -> * [flags 00]"
        );
        assert_ne!(
            method_signature(&abc, &names, 0, true),
            method_signature(&abc, &names, 1, true)
        );
    }

    #[test]
    fn empty_param_name_matches_absent_only_when_non_strict() {
        let mut abc = Abc::empty();
        abc.constants.strings = vec![String::new(), String::new(), "arg".to_owned()];
        abc.methods = vec![
            crate::abc::MethodInfo {
                param_types: vec![0],
                return_type: 0,
                name: 0,
                flags: 0x80,
                optional: vec![],
                param_names: vec![0],
            },
            crate::abc::MethodInfo {
                param_types: vec![0],
                return_type: 0,
                name: 0,
                flags: 0x80,
                optional: vec![],
                param_names: vec![1],
            },
            crate::abc::MethodInfo {
                param_types: vec![0],
                return_type: 0,
                name: 0,
                flags: 0x80,
                optional: vec![],
                param_names: vec![2],
            },
            crate::abc::MethodInfo {
                param_types: vec![0],
                return_type: 0,
                name: 0,
                flags: 0x80,
                optional: vec![],
                param_names: vec![99],
            },
        ];
        let names = abc.build_name_cache(true);
        assert_eq!(
            method_signature(&abc, &names, 0, false),
            method_signature(&abc, &names, 1, false)
        );
        assert_eq!(
            method_signature(&abc, &names, 0, false),
            "(*) -> * [flags 80]"
        );
        assert_eq!(
            method_signature(&abc, &names, 2, false),
            "(\"arg\": *) -> * [flags 80]"
        );
        assert_eq!(
            method_signature(&abc, &names, 3, false),
            "(UnknownString(99): *) -> * [flags 80]"
        );
        assert_ne!(
            method_signature(&abc, &names, 0, true),
            method_signature(&abc, &names, 1, true)
        );
        assert_eq!(
            method_signature(&abc, &names, 1, true),
            "(\"\": *) -> * [flags 80]"
        );
    }
}
