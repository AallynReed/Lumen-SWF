//! The comparison mask is a consumer of the shared rendered-ActionScript lexer.

use crate::diff::lex::{Cursor, CursorState, Token};

/// One rendered line with every generated `\u{2}local<N>` identifier replaced by `local#`, plus
/// the numbers in appearance order; lexical state carries from line to line. `None` when no
/// marked generated local appears outside a string literal or comment: such a line needs no
/// register-specific alignment.
///
/// The `\u{2}` marker is emitted only by the AS3 AST projection for compiler-allocated
/// registers, so a real user identifier named `local1` is never masked, even when a whole
/// user-visible `local1..localN` block is renamed.
#[derive(Default)]
pub(in crate::diff) struct LocalMasker {
    state: CursorState,
}

impl crate::diff::line_diff::LocalRegisterMask for LocalMasker {
    fn mask_line(&mut self, line: &str) -> Option<(String, Vec<u32>)> {
        self.line(line)
    }
}

/// The secondary-alignment masks of the AS3 semantic view: marked generated `local<N>`
/// registers erased, lexical state carried across lines. Handed to `diff_lines_by_key` so the
/// line differ can realign generated-name renumbering without knowing AS3 lexing itself.
pub(in crate::diff) fn local_register_mask() -> Box<dyn crate::diff::line_diff::LocalRegisterMask> {
    Box::new(LocalMasker::default())
}

impl LocalMasker {
    pub(in crate::diff) fn line(&mut self, line: &str) -> Option<(String, Vec<u32>)> {
        let mut out = String::with_capacity(line.len());
        let mut numbers = Vec::new();
        let mut cursor = Cursor::continuing_with_state(line, self.state.clone());
        let mut prev_word: Option<&str> = None;
        let mut tagged_reg = false;
        let mut marker_previous: Option<char> = None;
        loop {
            let previous = cursor.previous();
            let Some(token) = cursor.next() else {
                break;
            };
            match token {
                Token::Symbol('\u{2}') => {
                    out.push('\u{2}');
                    tagged_reg = true;
                    marker_previous = previous;
                    continue;
                }
                Token::Identifier(word) if tagged_reg => {
                    tagged_reg = false;
                    let effective_previous = marker_previous.take();
                    let mut lookahead = cursor.clone();
                    lookahead.skip_trivia();
                    let next_non_ws = lookahead.rest().chars().next();
                    let in_object_literal = {
                        let stack = cursor.brace_stack();
                        stack.last().copied().unwrap_or(false)
                    };
                    let is_obj_key = in_object_literal
                        && matches!(effective_previous, None | Some('{') | Some(','))
                        && next_non_ws == Some(':');
                    let is_label = !in_object_literal
                        && matches!(effective_previous, None | Some(';') | Some('{') | Some('}'))
                        && next_non_ws == Some(':');
                    let is_non_reg_decl = matches!(
                        prev_word,
                        Some("function" | "class" | "interface" | "package" | "namespace" | "get" | "set")
                    );
                    let generated = (effective_previous != Some('.')
                        && !is_obj_key
                        && !is_label
                        && !is_non_reg_decl)
                        .then(|| {
                            word.strip_prefix("local").filter(|suffix| {
                                !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
                            })
                        })
                        .flatten();
                    match generated.and_then(|digits| digits.parse::<u32>().ok()) {
                        Some(number) => {
                            out.push_str("local#");
                            numbers.push(number);
                        }
                        None => out.push_str(word),
                    }
                    prev_word = Some(word);
                }
                Token::LineComment(text)
                | Token::BlockComment(text)
                | Token::Whitespace(text) => {
                    tagged_reg = false;
                    out.push_str(text);
                }
                Token::Quoted(text) | Token::Regex(text) => {
                    tagged_reg = false;
                    prev_word = None;
                    out.push_str(text);
                }
                Token::Identifier(text) => {
                    tagged_reg = false;
                    prev_word = Some(text);
                    out.push_str(text);
                }
                Token::DotDotDot => {
                    tagged_reg = false;
                    prev_word = None;
                    out.push_str("...");
                }
                other => {
                    tagged_reg = false;
                    prev_word = None;
                    out.push(other.char().expect("non-delimited token has one character"));
                }
            }
        }
        self.state = cursor.state();
        (!numbers.is_empty()).then_some((out, numbers))
    }
}

#[cfg(test)]
mod tests {
    use super::LocalMasker;

    /// Masks one line as a one-line view. Generated registers in comparison keys carry the
    /// `\u{2}` marker the AST projection emits.
    fn mask(line: &str) -> Option<(String, Vec<u32>)> {
        LocalMasker::default().line(line)
    }

    fn generated(digits: &str) -> String {
        format!("\u{2}local{digits}")
    }

    #[test]
    fn generated_locals_are_masked_outside_literals_comments_and_members() {
        let line = format!("   use({}, {});", generated("2"), generated("7"));
        let (masked, numbers) = mask(&line).expect("two generated locals");
        assert_eq!(masked, "   use(\u{2}local#, \u{2}local#);");
        assert_eq!(numbers, vec![2, 7]);

        // Real user identifiers named `localN` are not generated registers and are never masked.
        assert!(mask("   use(local2, local7);").is_none());
        assert!(mask("   use(param1);").is_none());
        assert!(mask("   trace(\"local3\");").is_none());
        assert!(mask("   // local3 stays").is_none());
        assert!(mask("   /** local3 */").is_none());

        // A member that happens to be named `localN` is not a register even when marked.
        assert!(mask(&format!("   obj.{};", generated("3"))).is_none());
        // ... but a marked register next to one is still masked.
        let mixed_line = format!("   obj.local3 = {};", generated("4"));
        let (mixed, numbers) = mask(&mixed_line).expect("one register");
        assert_eq!(mixed, "   obj.local3 = \u{2}local#;");
        assert_eq!(numbers, vec![4]);

        // A string next to a register keeps its text.
        let quoted_line = format!("   trace(\"local9\", {});", generated("5"));
        let (quoted, numbers) = mask(&quoted_line).expect("one register");
        assert_eq!(quoted, "   trace(\"local9\", \u{2}local#);");
        assert_eq!(numbers, vec![5]);

        // A regex literal keeps its text, while a rest/spread `... localN` is still a local.
        let regex_line = format!("   return /{}/gi;", generated("3"));
        assert!(mask(&regex_line).is_none());
        let rest_line = format!(
            "   function(... {}) {{ return /local3/g; }}",
            generated("4")
        );
        let (rest, numbers) = mask(&rest_line).expect("one register");
        assert_eq!(rest, "   function(... \u{2}local#) { return /local3/g; }");
        assert_eq!(numbers, vec![4]);

        // A block comment opened on one line is documentation through the next: a marked
        // generated `localN` inside it is not a register, so neither line contributes a mask key.
        let mut masker = LocalMasker::default();
        assert!(masker
            .line(&format!("   /* {} here", generated("3")))
            .is_none());
        assert!(masker
            .line(&format!("      {} too */", generated("4")))
            .is_none());
        // After the comment closes, a register on the same line is masked again.
        let closed_line = format!("   /* x */ use({});", generated("6"));
        let (closed, numbers) = masker.line(&closed_line).expect("one register");
        assert_eq!(closed, "   /* x */ use(\u{2}local#);");
        assert_eq!(numbers, vec![6]);
    }

    #[test]
    fn real_locals_are_never_masked_while_marked_registers_realign() {
        // A user-visible `local1..localN` block rename must not be treated as generated-register
        // renumbering, even with a line inserted at the top.
        let mut masker = LocalMasker::default();
        for line in ["   var local1:int = 1;", "   var local2:int = 2;", "   return local1;"] {
            assert!(masker.line(line).is_none(), "{line}");
        }

        // Marked generated locals renumbering after a top insertion still produce one mask key
        // with the shifted numbers, so the line differ can fold the cascade.
        let old = [
            format!("   use({}, {});", generated("1"), generated("2")),
            format!("   return {};", generated("1")),
        ];
        let new = [
            format!("   use({}, {});", generated("2"), generated("3")),
            format!("   return {};", generated("2")),
        ];
        let mut old_masker = LocalMasker::default();
        let mut new_masker = LocalMasker::default();
        let old_masked: Vec<_> = old.iter().map(|l| old_masker.line(l).unwrap()).collect();
        let new_masked: Vec<_> = new.iter().map(|l| new_masker.line(l).unwrap()).collect();
        assert_eq!(old_masked[0].0, new_masked[0].0);
        assert_eq!(old_masked[0].1, vec![1, 2]);
        assert_eq!(new_masked[0].1, vec![2, 3]);
        assert_eq!(old_masked[1].0, new_masked[1].0);
        assert_eq!(old_masked[1].1, vec![1]);
        assert_eq!(new_masked[1].1, vec![2]);
    }

    #[test]
    fn brace_state_carries_across_lines_so_division_keeps_a_string() {
        // The object literal opens on line 2 and closes on line 4. Treating that `}` as a
        // statement end would read `/ local1, "/ local2"` as a regex literal and swallow the
        // string, hiding any generated register inside it.
        let mut masker = LocalMasker::default();
        assert!(masker.line("return [").is_none());
        assert!(masker.line("  {").is_none());
        assert!(masker.line("    a: 1").is_none());
        let tail = format!("  }} / {}, \"/ local2\"];", generated("1"));
        let (masked, numbers) = masker
            .line(&tail)
            .expect("one register after the closing brace");
        assert_eq!(masked, "  } / \u{2}local#, \"/ local2\"];");
        assert_eq!(numbers, vec![1]);
    }

    #[test]
    fn object_keys_labels_and_non_register_declarations_are_not_masked() {
        // Object keys named like registers are not generated registers even when marked.
        assert!(mask(&format!("return {{ {}: 1 }};", generated("2"))).is_none());
        let line = format!(
            "return {{ {}: {}, {}: 5 }};",
            generated("2"),
            generated("3"),
            generated("4")
        );
        let (masked, numbers) = mask(&line).expect("only value is a register");
        assert_eq!(
            masked,
            "return { \u{2}local2: \u{2}local#, \u{2}local4: 5 };"
        );
        assert_eq!(numbers, vec![3]);

        let mut multi = LocalMasker::default();
        assert!(multi.line("return {").is_none());
        assert!(multi.line("  local2: 1,").is_none());
        let line = format!("  local3: {}", generated("4"));
        let (masked, numbers) = multi
            .line(&line)
            .expect("value on multiline object line");
        assert_eq!(masked, "  local3: \u{2}local#");
        assert_eq!(numbers, vec![4]);
        assert!(multi.line("};").is_none());

        // Statement labels are not registers; marked registers in ternary expressions are.
        assert!(mask(&format!(
            "{}: while (ok) {{ break local2; }}",
            generated("2")
        ))
        .is_none());
        let line = format!("local2: return cond ? {} : local4;", generated("3"));
        let (masked, numbers) = mask(&line).expect("one marked ternary register");
        assert_eq!(masked, "local2: return cond ? \u{2}local# : local4;");
        assert_eq!(numbers, vec![3]);

        assert!(mask(&format!("function {}():void {{}}", generated("2"))).is_none());
        assert!(mask(&format!("class {} {{}}", generated("2"))).is_none());
        assert!(mask(&format!("interface {} {{}}", generated("2"))).is_none());
        assert!(mask(&format!("function get {}():int {{ return 1; }}", generated("2"))).is_none());
        assert!(mask(&format!("function set {}(v:int):void {{}}", generated("2"))).is_none());
        let line = format!("var {}:int = 1;", generated("2"));
        let (masked, numbers) = mask(&line).expect("var declaration register");
        assert_eq!(masked, "var \u{2}local#:int = 1;");
        assert_eq!(numbers, vec![2]);
    }

    #[test]
    fn cross_line_division_state_does_not_mask_inside_a_regex() {
        // Previous line ends with an operand, so a leading `/ local1 / 2` is division, not a
        // regex literal that would swallow the generated register.
        let mut masker = LocalMasker::default();
        let first = format!("   x = {}", generated("1"));
        let (masked, numbers) = masker.line(&first).expect("one register");
        assert_eq!(masked, "   x = \u{2}local#");
        assert_eq!(numbers, vec![1]);
        let second = format!("   / {} / 2;", generated("2"));
        let (masked, numbers) = masker.line(&second).expect("division keeps the register");
        assert_eq!(masked, "   / \u{2}local# / 2;");
        assert_eq!(numbers, vec![2]);
    }
}
