//! Strict byte-level validation for handwritten ABC fixtures used by the SWF diff tests.
//!
//! The production parser is deliberately tolerant: it keeps parsing past a truncated method
//! body, ignores trailing bytes, and does not check pool references or bytecode targets.
//! Fixtures written by hand need a stricter oracle so a typo cannot quietly turn a positive
//! case into a degraded-input case. This module walks the ABC payload independently (pools,
//! method/class/script/body tables, traits, exception tables and every byte of method code),
//! rejects unconsumed trailing bytes, verifies every pool/reference index, decodes every
//! instruction sequentially, and checks branch/switch/exception offsets against instruction
//! boundaries. It then cross-checks the production parser and requires an exact byte-for-byte
//! round trip.
//!
//! Fixtures that intentionally exercise malformed input are not silently skipped: callers
//! declare their expected defect kinds through
//! [`assert_deliberately_invalid_abc_fixture`], which fails if the bytes validate cleanly or
//! if any unexpected defect kind shows up.

use std::collections::BTreeSet;
use std::fmt;

use lumen::abc::opcodes::{def_in, Dialect, Operand};
use lumen::abc::{instance_flags, method_flags, mn_kind, ns_kind, trait_attr, Abc};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AbcFixtureDefectKind {
    /// Structural parse failure: truncation, malformed varint, unknown name/trait kind,
    /// invalid UTF-8, duplicate bodies, or an inconsistent body metadata header.
    Malformed,
    TrailingBytes,
    /// A structural index (pool entry, method, class, metadata, trait target) is out of range.
    PoolIndex,
    /// Method code could not be decoded sequentially (unknown opcode, truncated operand,
    /// invalid lookupswitch size, or an over-wide pushshort operand).
    BytecodeDecode,
    /// A bytecode operand names a constant pool or table entry that does not exist.
    BytecodeOperandIndex,
    /// A branch, lookupswitch base/case target is out of range or lands inside an instruction.
    BranchTarget,
    /// An exception start/end/target is out of range, reversed, or inside an instruction.
    ExceptionRange,
    /// An exception type/var multiname index does not exist.
    ExceptionIndex,
    /// A local register operand exceeds the body's `max_regs`.
    RegisterIndex,
    /// A scope operand exceeds the body's `max_scope_depth`.
    ScopeIndex,
    /// The production parser accepted the bytes but reserializing them changed the bytes.
    RoundTrip,
}

impl AbcFixtureDefectKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AbcFixtureDefectKind::Malformed => "malformed",
            AbcFixtureDefectKind::TrailingBytes => "trailing-bytes",
            AbcFixtureDefectKind::PoolIndex => "pool-index",
            AbcFixtureDefectKind::BytecodeDecode => "bytecode-decode",
            AbcFixtureDefectKind::BytecodeOperandIndex => "bytecode-operand-index",
            AbcFixtureDefectKind::BranchTarget => "branch-target",
            AbcFixtureDefectKind::ExceptionRange => "exception-range",
            AbcFixtureDefectKind::ExceptionIndex => "exception-index",
            AbcFixtureDefectKind::RegisterIndex => "register-index",
            AbcFixtureDefectKind::ScopeIndex => "scope-index",
            AbcFixtureDefectKind::RoundTrip => "round-trip",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbcFixtureDefect {
    pub kind: AbcFixtureDefectKind,
    pub detail: String,
}

impl fmt::Display for AbcFixtureDefect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.as_str(), self.detail)
    }
}

/// Validates one ABC payload. `Ok(())` means every byte belongs to the ABC, every index and
/// instruction target is legal, and the production parser round-trips the exact bytes.
pub fn validate_abc_fixture(bytes: &[u8]) -> Result<(), Vec<AbcFixtureDefect>> {
    let mut defects = Vec::new();
    let layout = match parse_abc(bytes, &mut defects) {
        Ok(layout) => layout,
        Err(message) => {
            defects.push(AbcFixtureDefect::new(
                AbcFixtureDefectKind::Malformed,
                message,
            ));
            return Err(defects);
        }
    };
    check_production_parse(bytes, &layout, &mut defects);
    if defects.is_empty() {
        Ok(())
    } else {
        Err(defects)
    }
}

/// Panics with every defect when a healthy fixture is not byte-level legal.
pub fn assert_valid_abc_fixture(bytes: &[u8], label: &str) {
    if let Err(defects) = validate_abc_fixture(bytes) {
        panic!(
            "{label}: ABC fixture is not byte-level legal ({} bytes):\n{}",
            bytes.len(),
            format_defects(&defects)
        );
    }
}

/// Panics unless the bytes are rejected, every reported defect kind is listed in `expected`,
/// and every listed kind is actually reported. This is for fixtures that deliberately contain
/// malformed input; it keeps the exemption explicit and still catches accidental extra damage.
pub fn assert_deliberately_invalid_abc_fixture(
    bytes: &[u8],
    label: &str,
    expected: &[AbcFixtureDefectKind],
) {
    let defects = match validate_abc_fixture(bytes) {
        Ok(()) => panic!(
            "{label}: fixture was expected to be deliberately invalid, but it validated cleanly"
        ),
        Err(defects) => defects,
    };
    if let Some(unexpected) = defects.iter().find(|d| !expected.contains(&d.kind)) {
        panic!(
            "{label}: unexpected defect kind for a deliberate-corruption fixture: {unexpected}\n\
             expected kinds: {expected:?}\nall defects:\n{}",
            format_defects(&defects)
        );
    }
    for kind in expected {
        if !defects.iter().any(|d| d.kind == *kind) {
            panic!(
                "{label}: expected deliberate defect kind {kind:?} was not reported\nall defects:\n{}",
                format_defects(&defects)
            );
        }
    }
}

fn format_defects(defects: &[AbcFixtureDefect]) -> String {
    defects
        .iter()
        .map(|d| format!("  - {d}"))
        .collect::<Vec<_>>()
        .join("\n")
}

impl AbcFixtureDefect {
    fn new(kind: AbcFixtureDefectKind, detail: impl Into<String>) -> Self {
        AbcFixtureDefect {
            kind,
            detail: detail.into(),
        }
    }

    fn push(
        defects: &mut Vec<AbcFixtureDefect>,
        kind: AbcFixtureDefectKind,
        detail: impl Into<String>,
    ) {
        defects.push(Self::new(kind, detail));
    }
}

const STRING_POOL: &str = "string pool";
const NAMESPACE_POOL: &str = "namespace pool";
const NS_SET_POOL: &str = "ns_set pool";
const MULTINAME_POOL: &str = "multiname pool";
const INT_POOL: &str = "int pool";
const UINT_POOL: &str = "uint pool";
const DOUBLE_POOL: &str = "double pool";
const DECIMAL_POOL: &str = "decimal pool";
const FLOAT_POOL: &str = "float pool";

#[derive(Debug)]
struct Layout {
    minor: u16,
    major: u16,
    ints: usize,
    uints: usize,
    doubles: usize,
    decimals: usize,
    floats: usize,
    strings: usize,
    namespaces: usize,
    ns_sets: usize,
    multinames: usize,
    methods: usize,
    metadata: usize,
    instances: usize,
    classes: usize,
    scripts: usize,
    bodies: usize,
}

impl Layout {
    fn dialect(&self) -> Dialect {
        Dialect::of(self.major, self.minor)
    }

    fn has_exception_names(&self) -> bool {
        (self.major, self.minor) > (46, 15)
    }
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Cursor { data, pos: 0 }
    }

    fn pos(&self) -> usize {
        self.pos
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn eof_message(&self, what: &str) -> String {
        format!(
            "unexpected end of data while reading {what} at byte 0x{:x}",
            self.pos
        )
    }

    fn u8(&mut self, what: &str) -> Result<u8, String> {
        if self.pos >= self.data.len() {
            return Err(self.eof_message(what));
        }
        let byte = self.data[self.pos];
        self.pos += 1;
        Ok(byte)
    }

    fn bytes(&mut self, count: usize, what: &str) -> Result<&'a [u8], String> {
        if count > self.remaining() {
            return Err(format!(
                "unexpected end of data while reading {what}: need {count} bytes at byte 0x{:x}, only {} remain",
                self.pos,
                self.remaining()
            ));
        }
        let slice = &self.data[self.pos..self.pos + count];
        self.pos += count;
        Ok(slice)
    }

    fn u16(&mut self, what: &str) -> Result<u16, String> {
        let bytes = self.bytes(2, what)?;
        Ok(u16::from_le_bytes(bytes.try_into().unwrap()))
    }

    fn u32(&mut self, what: &str) -> Result<u32, String> {
        let bytes = self.bytes(4, what)?;
        Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
    }

    fn varint(&mut self, bits: u32, what: &str) -> Result<u64, String> {
        let start = self.pos;
        let mut value: u64 = 0;
        for i in 0..5 {
            let byte = self.u8(what)?;
            if i == 4 && byte & 0x80 != 0 {
                return Err(format!(
                    "{what}: variable-length integer continues past five bytes at byte 0x{start:x}"
                ));
            }
            if i == 4 && bits == 32 && byte & 0x70 != 0 {
                return Err(format!(
                    "{what}: u32 variable-length integer overflows 32 bits at byte 0x{start:x}"
                ));
            }
            value |= ((byte & 0x7f) as u64) << (7 * i);
            if byte & 0x80 == 0 {
                if i > 0 && byte == 0 {
                    return Err(format!(
                        "{what}: non-canonical variable-length integer at byte 0x{start:x}"
                    ));
                }
                return Ok(value);
            }
        }
        Err(format!(
            "{what}: variable-length integer continues past five bytes at byte 0x{start:x}"
        ))
    }

    fn u32v(&mut self, what: &str) -> Result<u32, String> {
        self.varint(32, what).map(|v| v as u32)
    }

    fn u30(&mut self, what: &str) -> Result<usize, String> {
        let start = self.pos;
        let value = self.u32v(what)?;
        if value > 0x3fff_ffff {
            return Err(format!(
                "{what}: u30 value 0x{value:x} exceeds 30 bits at byte 0x{start:x}"
            ));
        }
        Ok(value as usize)
    }

    fn s32v(&mut self, what: &str) -> Result<i32, String> {
        Ok(self.u32v(what)? as i32)
    }

    fn s24(&mut self, what: &str) -> Result<i64, String> {
        let bytes = self.bytes(3, what)?;
        let raw = bytes[0] as i32 | (bytes[1] as i32) << 8 | (bytes[2] as i32) << 16;
        Ok(((raw << 8) >> 8) as i64)
    }

    fn i8(&mut self, what: &str) -> Result<i8, String> {
        Ok(self.u8(what)? as i8)
    }
}

fn check_index(defects: &mut Vec<AbcFixtureDefect>, index: usize, len: usize, what: &str) {
    if index >= len {
        AbcFixtureDefect::push(
            defects,
            AbcFixtureDefectKind::PoolIndex,
            format!("{what}: index {index} is out of bounds for size {len}"),
        );
    }
}

fn check_exception_index(
    defects: &mut Vec<AbcFixtureDefect>,
    index: usize,
    len: usize,
    what: &str,
) {
    if index >= len {
        AbcFixtureDefect::push(
            defects,
            AbcFixtureDefectKind::ExceptionIndex,
            format!("{what}: multiname index {index} is out of bounds for size {len}"),
        );
    }
}

fn check_operand_index(
    defects: &mut Vec<AbcFixtureDefect>,
    index: usize,
    len: usize,
    what: &str,
    code_offset: usize,
) {
    if index >= len {
        AbcFixtureDefect::push(
            defects,
            AbcFixtureDefectKind::BytecodeOperandIndex,
            format!("method code at 0x{code_offset:04x}: {what}: operand index {index} is out of bounds for size {len}"),
        );
    }
}

fn check_value_kind(
    kind: u8,
    index: usize,
    layout: &Layout,
    defects: &mut Vec<AbcFixtureDefect>,
    what: &str,
) -> Result<(), String> {
    match kind {
        0x01 => check_index(defects, index, layout.strings, what),
        0x02 => {
            if layout.minor >= 17 {
                check_index(defects, index, layout.decimals, what);
            } else {
                check_index(defects, index, layout.floats, what);
            }
        }
        0x03 => check_index(defects, index, layout.ints, what),
        0x04 => check_index(defects, index, layout.uints, what),
        0x06 => check_index(defects, index, layout.doubles, what),
        0x05 | 0x08 | 0x16 | 0x17 | 0x18 | 0x19 | 0x1a => {
            check_index(defects, index, layout.namespaces, what);
        }
        0x00 | 0x0a | 0x0b | 0x0c => {}
        unknown => return Err(format!("{what}: unknown value kind 0x{unknown:02x}")),
    }
    Ok(())
}

fn parse_traits(
    c: &mut Cursor<'_>,
    layout: &Layout,
    defects: &mut Vec<AbcFixtureDefect>,
) -> Result<(), String> {
    let count = c.u30("trait count")?;
    for _ in 0..count {
        let name = c.u30("trait name")?;
        check_index(defects, name, layout.multinames, "trait name");
        let kind = c.u8("trait kind")?;
        let attrs = kind >> 4;
        let low = kind & 0x0f;
        if attrs & !0x07 != 0 {
            return Err(format!(
                "trait at byte 0x{:x} uses undefined attribute bits 0x{attrs:x}",
                c.pos() - 1
            ));
        }
        match low {
            0 | 6 => {
                let _slot_id = c.u30("slot trait id")?;
                let type_name = c.u30("slot trait type")?;
                check_index(
                    defects,
                    type_name,
                    layout.multinames,
                    "slot trait type name",
                );
                let value_index = c.u30("slot trait value index")?;
                if value_index != 0 {
                    let value_kind = c.u8("slot trait value kind")?;
                    check_value_kind(value_kind, value_index, layout, defects, "slot trait value")?;
                }
            }
            1..=3 => {
                let _disp_id = c.u30("method trait dispatch id")?;
                let method = c.u30("method trait method index")?;
                check_index(defects, method, layout.methods, "method trait method");
            }
            4 => {
                let _slot_id = c.u30("class trait slot id")?;
                let class = c.u30("class trait class index")?;
                check_index(defects, class, layout.classes, "class trait class");
            }
            5 => {
                let _slot_id = c.u30("function trait slot id")?;
                let method = c.u30("function trait method index")?;
                check_index(defects, method, layout.methods, "function trait method");
            }
            unknown => {
                return Err(format!(
                    "trait at byte 0x{:x} has unknown kind {unknown}",
                    c.pos() - 1
                ))
            }
        }
        if attrs & trait_attr::METADATA != 0 {
            let metadata_count = c.u30("trait metadata count")?;
            for _ in 0..metadata_count {
                let metadata = c.u30("trait metadata index")?;
                check_index(defects, metadata, layout.metadata, "trait metadata");
            }
        }
    }
    Ok(())
}

fn parse_abc(data: &[u8], defects: &mut Vec<AbcFixtureDefect>) -> Result<Layout, String> {
    let mut c = Cursor::new(data);
    let minor = c.u16("ABC minor version")?;
    let major = c.u16("ABC major version")?;

    let ints_count = c.u30("int pool count")?;
    let ints = ints_count.max(1);
    for _ in 1..ints_count {
        c.s32v("int pool entry")?;
    }
    let uint_count = c.u30("uint pool count")?;
    let uints = uint_count.max(1);
    for _ in 1..uint_count {
        c.u32v("uint pool entry")?;
    }
    let double_count = c.u30("double pool count")?;
    let doubles = double_count.max(1);
    for _ in 1..double_count {
        c.bytes(8, "double pool entry")?;
    }
    let decimals = if minor >= 17 {
        let count = c.u30("decimal pool count")?;
        for _ in 1..count {
            c.bytes(16, "decimal pool entry")?;
        }
        count.max(1)
    } else {
        0
    };
    let floats = if (major, minor) >= (47, 16) {
        let count = c.u30("float pool count")?;
        for _ in 1..count {
            c.bytes(4, "float pool entry")?;
        }
        count.max(1)
    } else {
        0
    };

    let string_count = c.u30("string pool count")?;
    let strings = string_count.max(1);
    for index in 1..string_count {
        let len = c.u30("string length")?;
        let offset = c.pos();
        let bytes = c.bytes(len, "string bytes")?;
        if std::str::from_utf8(bytes).is_err() {
            AbcFixtureDefect::push(
                defects,
                AbcFixtureDefectKind::Malformed,
                format!("{STRING_POOL} entry {index} at byte 0x{offset:x} is not valid UTF-8"),
            );
        }
    }

    let namespace_count = c.u30("namespace pool count")?;
    let namespaces = namespace_count.max(1);
    for index in 1..namespace_count {
        let kind_offset = c.pos();
        let kind = c.u8("namespace kind")?;
        if !ns_kind::ALL.contains(&kind) {
            return Err(format!("{NAMESPACE_POOL} entry {index} at byte 0x{kind_offset:x} has unknown kind 0x{kind:02x}"));
        }
        let name = c.u30("namespace name index")?;
        check_index(
            defects,
            name,
            strings,
            &format!("{NAMESPACE_POOL} entry {index} name"),
        );
    }

    let ns_set_count = c.u30("ns_set pool count")?;
    let ns_sets = ns_set_count.max(1);
    for index in 1..ns_set_count {
        let count = c.u30("ns_set count")?;
        for _ in 0..count {
            let ns = c.u30("ns_set namespace index")?;
            check_index(
                defects,
                ns,
                namespaces,
                &format!("{NS_SET_POOL} entry {index}"),
            );
        }
    }

    let multiname_count = c.u30("multiname pool count")?;
    let multinames = multiname_count.max(1);
    for index in 1..multiname_count {
        let kind_offset = c.pos();
        let kind = c.u8("multiname kind")?;
        let entry = format!("{MULTINAME_POOL} entry {index}");
        match kind {
            mn_kind::QNAME | mn_kind::QNAME_A => {
                let ns = c.u30("multiname namespace index")?;
                check_index(defects, ns, namespaces, &format!("{entry} namespace"));
                let name = c.u30("multiname name index")?;
                check_index(defects, name, strings, &format!("{entry} name"));
            }
            mn_kind::RTQNAME | mn_kind::RTQNAME_A => {
                let name = c.u30("multiname name index")?;
                check_index(defects, name, strings, &format!("{entry} name"));
            }
            mn_kind::RTQNAME_L | mn_kind::RTQNAME_LA => {}
            mn_kind::MULTINAME | mn_kind::MULTINAME_A => {
                let name = c.u30("multiname name index")?;
                check_index(defects, name, strings, &format!("{entry} name"));
                let set = c.u30("multiname ns_set index")?;
                check_index(defects, set, ns_sets, &format!("{entry} ns_set"));
            }
            mn_kind::MULTINAME_L | mn_kind::MULTINAME_LA => {
                let set = c.u30("multiname ns_set index")?;
                check_index(defects, set, ns_sets, &format!("{entry} ns_set"));
            }
            mn_kind::TYPENAME => {
                let name = c.u30("typename name multiname index")?;
                check_index(defects, name, multinames, &format!("{entry} name"));
                let count = c.u30("typename parameter count")?;
                for _ in 0..count {
                    let param = c.u30("typename parameter multiname index")?;
                    check_index(defects, param, multinames, &format!("{entry} parameter"));
                }
            }
            unknown => {
                return Err(format!("{MULTINAME_POOL} entry {index} at byte 0x{kind_offset:x} has unknown kind 0x{unknown:02x}"));
            }
        }
    }

    let method_count = c.u30("method count")?;
    for index in 0..method_count {
        let param_count = c.u30("method parameter count")?;
        let return_type = c.u30("method return type")?;
        check_index(
            defects,
            return_type,
            multinames,
            &format!("method {index} return type"),
        );
        for _ in 0..param_count {
            let param_type = c.u30("method parameter type")?;
            check_index(
                defects,
                param_type,
                multinames,
                &format!("method {index} parameter type"),
            );
        }
        let name = c.u30("method name")?;
        check_index(defects, name, strings, &format!("method {index} name"));
        let flags = c.u8("method flags")?;
        if flags & method_flags::HAS_OPTIONAL != 0 {
            let optional_count = c.u30("method optional count")?;
            if optional_count > param_count {
                AbcFixtureDefect::push(
                    defects,
                    AbcFixtureDefectKind::Malformed,
                    format!("method {index}: {optional_count} optional values for {param_count} parameters"),
                );
            }
            for _ in 0..optional_count {
                let value_index = c.u30("method optional value index")?;
                let value_kind = c.u8("method optional value kind")?;
                check_value_kind(
                    value_kind,
                    value_index,
                    &Layout {
                        minor,
                        major,
                        ints,
                        uints,
                        doubles,
                        decimals,
                        floats,
                        strings,
                        namespaces,
                        ns_sets,
                        multinames,
                        methods: method_count,
                        metadata: 0,
                        instances: 0,
                        classes: 0,
                        scripts: 0,
                        bodies: 0,
                    },
                    defects,
                    &format!("method {index} optional value"),
                )?;
            }
        }
        if flags & method_flags::HAS_PARAM_NAMES != 0 {
            for _ in 0..param_count {
                let param_name = c.u30("method parameter name")?;
                check_index(
                    defects,
                    param_name,
                    strings,
                    &format!("method {index} parameter name"),
                );
            }
        }
    }

    let metadata_count = c.u30("metadata count")?;
    for index in 0..metadata_count {
        let name = c.u30("metadata name")?;
        check_index(defects, name, strings, &format!("metadata {index} name"));
        let value_count = c.u30("metadata value count")?;
        for _ in 0..value_count {
            let key = c.u30("metadata key")?;
            check_index(defects, key, strings, &format!("metadata {index} key"));
        }
        for _ in 0..value_count {
            let value = c.u30("metadata value")?;
            check_index(defects, value, strings, &format!("metadata {index} value"));
        }
    }

    let instance_count = c.u30("instance count")?;
    let mut layout = Layout {
        minor,
        major,
        ints,
        uints,
        doubles,
        decimals,
        floats,
        strings,
        namespaces,
        ns_sets,
        multinames,
        methods: method_count,
        metadata: metadata_count,
        instances: instance_count,
        classes: instance_count,
        scripts: 0,
        bodies: 0,
    };

    for index in 0..instance_count {
        let name = c.u30("instance name")?;
        check_index(defects, name, multinames, &format!("instance {index} name"));
        let super_name = c.u30("instance super name")?;
        check_index(
            defects,
            super_name,
            multinames,
            &format!("instance {index} super name"),
        );
        let flags = c.u8("instance flags")?;
        if flags & !0x1f != 0 {
            AbcFixtureDefect::push(
                defects,
                AbcFixtureDefectKind::Malformed,
                format!("instance {index} flags 0x{flags:02x} use undefined bits"),
            );
        }
        if flags & instance_flags::PROTECTED_NS != 0 {
            let protected_ns = c.u30("instance protected namespace")?;
            check_index(
                defects,
                protected_ns,
                namespaces,
                &format!("instance {index} protected namespace"),
            );
        }
        let interface_count = c.u30("instance interface count")?;
        for _ in 0..interface_count {
            let interface = c.u30("instance interface")?;
            check_index(
                defects,
                interface,
                multinames,
                &format!("instance {index} interface"),
            );
        }
        let iinit = c.u30("instance initializer method")?;
        check_index(
            defects,
            iinit,
            method_count,
            &format!("instance {index} initializer"),
        );
        parse_traits(&mut c, &layout, defects)?;
    }

    for index in 0..instance_count {
        let cinit = c.u30("class initializer method")?;
        check_index(
            defects,
            cinit,
            method_count,
            &format!("class {index} initializer"),
        );
        parse_traits(&mut c, &layout, defects)?;
    }

    let script_count = c.u30("script count")?;
    layout.scripts = script_count;
    for index in 0..script_count {
        let init = c.u30("script initializer method")?;
        check_index(
            defects,
            init,
            method_count,
            &format!("script {index} initializer"),
        );
        parse_traits(&mut c, &layout, defects)?;
    }

    let body_count = c.u30("method body count")?;
    layout.bodies = body_count;
    let mut body_methods = BTreeSet::new();
    let has_exception_names = layout.has_exception_names();
    let dialect = layout.dialect();
    for index in 0..body_count {
        let method = c.u30("method body method index")?;
        check_index(
            defects,
            method,
            method_count,
            &format!("method body {index} method"),
        );
        if !body_methods.insert(method) {
            AbcFixtureDefect::push(
                defects,
                AbcFixtureDefectKind::Malformed,
                format!("method body {index} repeats method {method}; bodies must map one-to-one"),
            );
        }
        let max_stack = c.u30("method body max stack")?;
        let _ = max_stack;
        let max_regs = c.u30("method body max registers")?;
        let init_scope_depth = c.u30("method body initial scope depth")?;
        let max_scope_depth = c.u30("method body max scope depth")?;
        if init_scope_depth > max_scope_depth {
            AbcFixtureDefect::push(
                defects,
                AbcFixtureDefectKind::Malformed,
                format!(
                    "method body {index}: initial scope depth {init_scope_depth} exceeds max scope depth {max_scope_depth}"
                ),
            );
        }
        let code_len = c.u30("method body code length")?;
        let code_offset = c.pos();
        let code = c.bytes(code_len, "method body code")?;
        let exception_count = c.u30("method body exception count")?;
        let mut exceptions = Vec::with_capacity(exception_count.min(1024));
        for exception_index in 0..exception_count {
            let start = c.u30("exception start")?;
            let end = c.u30("exception end")?;
            let target = c.u30("exception target")?;
            let type_name = c.u30("exception type name")?;
            check_exception_index(
                defects,
                type_name,
                multinames,
                &format!("method body {index} exception {exception_index} type"),
            );
            if has_exception_names {
                let var_name = c.u30("exception variable name")?;
                check_exception_index(
                    defects,
                    var_name,
                    multinames,
                    &format!("method body {index} exception {exception_index} variable"),
                );
            }
            exceptions.push((start, end, target));
        }
        parse_traits(&mut c, &layout, defects)?;

        validate_code(
            code,
            code_offset,
            max_regs,
            max_scope_depth,
            dialect,
            &layout,
            exception_count,
            &exceptions,
            defects,
        );
    }

    if c.remaining() != 0 {
        AbcFixtureDefect::push(
            defects,
            AbcFixtureDefectKind::TrailingBytes,
            format!(
                "{} unconsumed trailing bytes after the last method body, starting at byte 0x{:x}",
                c.remaining(),
                c.pos()
            ),
        );
    }

    Ok(layout)
}

fn validate_code(
    code: &[u8],
    code_offset: usize,
    max_regs: usize,
    max_scope_depth: usize,
    dialect: Dialect,
    layout: &Layout,
    exception_count: usize,
    exceptions: &[(usize, usize, usize)],
    defects: &mut Vec<AbcFixtureDefect>,
) {
    let mut starts = BTreeSet::new();
    let mut targets: Vec<(usize, u8, i64)> = Vec::new();
    let mut pos = 0usize;
    let mut decode_failed = false;

    while pos < code.len() {
        let start = pos;
        let at = code_offset + start;
        starts.insert(start);
        let op = code[pos];
        pos += 1;
        let Some(definition) = def_in(op, dialect) else {
            AbcFixtureDefect::push(
                defects,
                AbcFixtureDefectKind::BytecodeDecode,
                format!("method code at 0x{at:04x}: unknown opcode 0x{op:02x}"),
            );
            decode_failed = true;
            break;
        };
        if (0xd0..=0xd7).contains(&op) {
            let register = ((op - 0xd0) & 3) as usize;
            if register >= max_regs {
                AbcFixtureDefect::push(
                    defects,
                    AbcFixtureDefectKind::RegisterIndex,
                    format!("method code at 0x{at:04x}: implicit register {register} exceeds max_regs {max_regs}"),
                );
            }
        }

        let mut reader = Cursor::new(&code[pos..]);
        let mut end_relative = Vec::new();
        let mut start_relative = Vec::new();
        let operands: Result<(), String> = (|| {
            for operand in definition.operands {
                match operand {
                    Operand::Offset => {
                        let value = reader.s24("branch offset")?;
                        end_relative.push((start, op, value));
                    }
                    Operand::CaseBaseoffset => {
                        let value = reader.s24("lookupswitch base offset")?;
                        start_relative.push((start, op, value));
                    }
                    Operand::OptCaseOffsets => {
                        let count = reader.u30("lookupswitch case count")?;
                        if count.saturating_add(1) > reader.remaining() / 3 {
                            return Err(format!(
                                "lookupswitch case count {count} exceeds the {} remaining code bytes",
                                reader.remaining()
                            ));
                        }
                        for _ in 0..=count {
                            let value = reader.s24("lookupswitch case offset")?;
                            start_relative.push((start, op, value));
                        }
                    }
                    Operand::OptS8 => {
                        let _ = reader.i8("pushbyte operand")?;
                    }
                    Operand::OptS16 => {
                        let value = reader.u30("pushshort operand")?;
                        if value > 0xffff {
                            return Err(format!("pushshort operand 0x{value:x} exceeds 16 bits"));
                        }
                    }
                    Operand::DebugType => {
                        let _ = reader.u8("debug type")?;
                    }
                    Operand::RegisterIndex => {
                        let register = reader.u8("debug register")? as usize;
                        if register >= max_regs {
                            AbcFixtureDefect::push(
                                defects,
                                AbcFixtureDefectKind::RegisterIndex,
                                format!("method code at 0x{at:04x}: debug register {register} exceeds max_regs {max_regs}"),
                            );
                        }
                    }
                    Operand::LocalRegIndex => {
                        let register = reader.u30("local register")?;
                        if register >= max_regs {
                            AbcFixtureDefect::push(
                                defects,
                                AbcFixtureDefectKind::RegisterIndex,
                                format!("method code at 0x{at:04x}: local register {register} exceeds max_regs {max_regs}"),
                            );
                        }
                    }
                    Operand::ScopeIndex => {
                        // AVM2 encodes getscopeobject's scope index as a single u8, while
                        // getouterscope uses a u30.
                        let scope = if op == 0x65 {
                            reader.u8("getscopeobject scope index")? as usize
                        } else {
                            reader.u30("getouterscope scope index")?
                        };
                        if scope >= max_scope_depth {
                            AbcFixtureDefect::push(
                                defects,
                                AbcFixtureDefectKind::ScopeIndex,
                                format!("method code at 0x{at:04x}: scope index {scope} exceeds max_scope_depth {max_scope_depth}"),
                            );
                        }
                    }
                    Operand::StringIndex => {
                        let index = reader.u30("string operand")?;
                        check_operand_index(defects, index, layout.strings, "string operand", at);
                    }
                    Operand::IntIndex => {
                        let index = reader.u30("int operand")?;
                        check_operand_index(defects, index, layout.ints, "int operand", at);
                    }
                    Operand::UintIndex => {
                        let index = reader.u30("uint operand")?;
                        check_operand_index(defects, index, layout.uints, "uint operand", at);
                    }
                    Operand::DoubleIndex => {
                        let index = reader.u30("double operand")?;
                        check_operand_index(defects, index, layout.doubles, "double operand", at);
                    }
                    Operand::DecimalIndex => {
                        let index = reader.u30("decimal operand")?;
                        check_operand_index(defects, index, layout.decimals, "decimal operand", at);
                    }
                    Operand::FloatIndex => {
                        let index = reader.u30("float operand")?;
                        check_operand_index(defects, index, layout.floats, "float operand", at);
                    }
                    Operand::NamespaceIndex => {
                        let index = reader.u30("namespace operand")?;
                        check_operand_index(
                            defects,
                            index,
                            layout.namespaces,
                            "namespace operand",
                            at,
                        );
                    }
                    Operand::MultinameIndex => {
                        let index = reader.u30("multiname operand")?;
                        check_operand_index(
                            defects,
                            index,
                            layout.multinames,
                            "multiname operand",
                            at,
                        );
                    }
                    Operand::MethodIndex => {
                        let index = reader.u30("method operand")?;
                        check_operand_index(defects, index, layout.methods, "method operand", at);
                    }
                    Operand::ClassIndex => {
                        let index = reader.u30("class operand")?;
                        check_operand_index(defects, index, layout.classes, "class operand", at);
                    }
                    Operand::ExceptionIndex => {
                        let index = reader.u30("exception operand")?;
                        check_operand_index(
                            defects,
                            index,
                            exception_count,
                            "exception operand",
                            at,
                        );
                    }
                    Operand::ArgCount
                    | Operand::DispatchId
                    | Operand::Float4Index
                    | Operand::Linenum
                    | Operand::NumberContext
                    | Operand::OptU30
                    | Operand::SlotIndex => {
                        let _ = reader.u30("instruction operand")?;
                    }
                }
            }
            Ok(())
        })();

        if let Err(message) = operands {
            AbcFixtureDefect::push(
                defects,
                AbcFixtureDefectKind::BytecodeDecode,
                format!("method code at 0x{at:04x} (opcode 0x{op:02x}): {message}"),
            );
            decode_failed = true;
            break;
        }

        let end = pos + reader.pos();
        for (at, opcode, relative) in end_relative {
            targets.push((at, opcode, end as i64 + relative));
        }
        for (at, opcode, relative) in start_relative {
            targets.push((at, opcode, start as i64 + relative));
        }
        pos = end;
    }

    if decode_failed {
        return;
    }

    for (at, opcode, target) in targets {
        let at = code_offset + at;
        let valid =
            target >= 0 && target < code.len() as i64 && starts.contains(&(target as usize));
        if !valid {
            AbcFixtureDefect::push(
                defects,
                AbcFixtureDefectKind::BranchTarget,
                format!(
                    "method code at 0x{at:04x} (opcode 0x{opcode:02x}) targets 0x{target:x}, not an instruction boundary in {} bytes of code",
                    code.len()
                ),
            );
        }
    }

    for (exception_index, &(start, end, target)) in exceptions.iter().enumerate() {
        let mut reasons = Vec::new();
        if start > code.len() || !starts.contains(&start) {
            reasons.push(format!(
                "start {start} is not an instruction boundary or lies past code length {}",
                code.len()
            ));
        }
        if end > code.len() || (end < code.len() && !starts.contains(&end)) {
            reasons.push(format!(
                "end {end} is not an instruction boundary or lies past code length {}",
                code.len()
            ));
        }
        if start > end {
            reasons.push(format!("start {start} is greater than end {end}"));
        }
        if target >= code.len() || !starts.contains(&target) {
            reasons.push(format!(
                "target {target} is not an instruction boundary before code length {}",
                code.len()
            ));
        }
        if !reasons.is_empty() {
            AbcFixtureDefect::push(
                defects,
                AbcFixtureDefectKind::ExceptionRange,
                format!(
                    "method code at 0x{code_offset:04x}: exception {exception_index}: {}",
                    reasons.join("; ")
                ),
            );
        }
    }
}

fn check_production_parse(data: &[u8], layout: &Layout, defects: &mut Vec<AbcFixtureDefect>) {
    let (parsed, notes) = Abc::parse_with_notes(data);
    if notes.version != (layout.minor, layout.major) {
        AbcFixtureDefect::push(
            defects,
            AbcFixtureDefectKind::Malformed,
            format!(
                "production parser read version {:?}, independent parser read {:?}",
                notes.version,
                (layout.minor, layout.major)
            ),
        );
    }
    if notes.failed.is_some() {
        AbcFixtureDefect::push(
            defects,
            AbcFixtureDefectKind::Malformed,
            format!(
                "production parser recorded a failing section: {:?}",
                notes.failed
            ),
        );
    }
    if notes.body_truncated_at.is_some() {
        AbcFixtureDefect::push(
            defects,
            AbcFixtureDefectKind::Malformed,
            format!(
                "production parser silently stopped at truncated body {:?}",
                notes.body_truncated_at
            ),
        );
    }
    if !notes.method_out_of_range.is_empty() {
        AbcFixtureDefect::push(
            defects,
            AbcFixtureDefectKind::PoolIndex,
            format!(
                "production parser discarded out-of-range body methods: {:?}",
                notes.method_out_of_range
            ),
        );
    }
    if !notes.duplicate_method_bodies.is_empty() {
        AbcFixtureDefect::push(
            defects,
            AbcFixtureDefectKind::Malformed,
            format!(
                "production parser discarded duplicate method bodies: {:?}",
                notes.duplicate_method_bodies
            ),
        );
    }
    if !notes.lossy_strings.is_empty() {
        AbcFixtureDefect::push(
            defects,
            AbcFixtureDefectKind::Malformed,
            format!(
                "production parser decoded strings lossily: {:?}",
                notes.lossy_strings
            ),
        );
    }
    if notes.trailing_bytes != 0 {
        AbcFixtureDefect::push(
            defects,
            AbcFixtureDefectKind::TrailingBytes,
            format!(
                "production parser reports {} trailing bytes",
                notes.trailing_bytes
            ),
        );
    }
    if notes.method_count != layout.methods {
        AbcFixtureDefect::push(
            defects,
            AbcFixtureDefectKind::Malformed,
            format!(
                "production parser read {} methods, independent parser read {}",
                notes.method_count, layout.methods
            ),
        );
    }
    if notes.body_count_declared != layout.bodies || notes.body_count_parsed != layout.bodies {
        AbcFixtureDefect::push(
            defects,
            AbcFixtureDefectKind::Malformed,
            format!(
                "production parser declared/parsed {}/{} bodies, independent parser read {}",
                notes.body_count_declared, notes.body_count_parsed, layout.bodies
            ),
        );
    }
    match parsed {
        Ok(abc) => {
            let reserialized = abc.to_bytes();
            if reserialized != data {
                AbcFixtureDefect::push(
                    defects,
                    AbcFixtureDefectKind::RoundTrip,
                    format!(
                        "production parser round-trip changed the bytes (input {} bytes, output {} bytes, first difference at {})",
                        data.len(),
                        reserialized.len(),
                        first_difference(data, &reserialized)
                    ),
                );
            }
        }
        Err(error) => {
            AbcFixtureDefect::push(
                defects,
                AbcFixtureDefectKind::Malformed,
                format!("production parser rejected the ABC: {error}"),
            );
        }
    }
}

fn first_difference(left: &[u8], right: &[u8]) -> String {
    let shared = left.len().min(right.len());
    match (0..shared).find(|&i| left[i] != right[i]) {
        Some(i) => format!("byte 0x{i:x} (0x{:02x} vs 0x{:02x})", left[i], right[i]),
        None => format!("length 0x{shared:x}"),
    }
}
