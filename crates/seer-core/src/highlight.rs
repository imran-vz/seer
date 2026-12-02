//! Syntax highlighting for previewed code, as token classes rather than
//! colours: the app picks a colour for each class from its theme, so a
//! change of appearance needs no second pass.
//!
//! Grammars are bat's (through `two-face`), parsed by syntect.

use std::ops::Range;
use std::sync::OnceLock;
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

/// What a run of code is, as far as colouring goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Token {
    Comment,
    String,
    /// Keywords, storage words and markup tags.
    Keyword,
    Number,
    /// `true`, `None`, character escapes and other named constants.
    Constant,
    Function,
    Type,
    /// A Markdown heading.
    Heading,
}

/// Runs within one line, by byte offset in that line, without its line
/// break. Uncoloured text is left out.
pub type Line = Vec<(Range<usize>, Token)>;

/// Highlights `text` with the grammar for the file `name` (by extension,
/// then by whole name for "Makefile" and the like, then by a "#!" line).
/// `None` when no grammar knows it, or the text is too long to be worth
/// colouring.
pub fn highlight(text: &str, name: &str) -> Option<Vec<Line>> {
    if text.len() > MAX_BYTES {
        return None;
    }
    let set = syntaxes();
    let syntax = syntax_for(set, text, name)?;
    let classes = Classes::new();
    let mut state = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    let mut lines = Vec::new();
    for line in LinesWithEndings::from(text) {
        let ops = state.parse_line(line, set).ok()?;
        let end = line.trim_end_matches(['\n', '\r']).len();
        let mut runs: Line = Vec::new();
        let mut from = 0;
        let push = |runs: &mut Line, range: Range<usize>, stack: &ScopeStack| {
            let range = range.start.min(end)..range.end.min(end);
            if range.is_empty() {
                return;
            }
            let Some(token) = classes.of(stack) else {
                return;
            };
            match runs.last_mut() {
                Some((last, t)) if *t == token && last.end == range.start => last.end = range.end,
                _ => runs.push((range, token)),
            }
        };
        for (at, op) in ops {
            push(&mut runs, from..at, &stack);
            stack.apply(&op).ok()?;
            from = at;
        }
        push(&mut runs, from..line.len(), &stack);
        lines.push(runs);
    }
    Some(lines)
}

/// Longest text that is coloured; past this a preview shows plain text,
/// which is quicker to read than a wait.
const MAX_BYTES: usize = 1 << 20;

fn syntaxes() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(two_face::syntax::extra_newlines)
}

fn syntax_for<'a>(set: &'a SyntaxSet, text: &str, name: &str) -> Option<&'a SyntaxReference> {
    let ext = name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    let plain = |s: &&SyntaxReference| s.name != "Plain Text";
    set.find_syntax_by_extension(ext)
        .or_else(|| set.find_syntax_by_extension(name))
        .or_else(|| set.find_syntax_by_first_line(text.lines().next().unwrap_or("")))
        .filter(plain)
}

/// Scope prefixes for each token, most specific first. The innermost scope
/// that matches one decides, so the quotes of a string ("punctuation…")
/// fall through to the string around them.
struct Classes(Vec<(Scope, Token)>);

impl Classes {
    fn new() -> Classes {
        use Token::*;
        let table = [
            ("comment", Comment),
            ("string", String),
            ("markup.raw", String),
            ("constant.numeric", Number),
            ("constant", Constant),
            ("support.constant", Constant),
            ("markup.heading", Heading),
            ("entity.name.function", Function),
            ("support.function", Function),
            ("variable.function", Function),
            ("meta.function-call.identifier", Function),
            ("entity.other.attribute-name", Function),
            ("markup.underline.link", Function),
            ("storage.type", Keyword),
            ("storage.modifier", Keyword),
            ("keyword.operator", Keyword),
            ("keyword", Keyword),
            ("entity.name.tag", Keyword),
            ("markup.bold", Keyword),
            ("entity.name.type", Type),
            ("entity.name.class", Type),
            ("entity.name.struct", Type),
            ("entity.name.enum", Type),
            ("entity.other.inherited-class", Type),
            ("support.type", Type),
            ("support.class", Type),
        ];
        Classes(
            table
                .into_iter()
                .filter_map(|(scope, token)| Some((Scope::new(scope).ok()?, token)))
                .collect(),
        )
    }

    fn of(&self, stack: &ScopeStack) -> Option<Token> {
        stack.as_slice().iter().rev().find_map(|scope| {
            self.0
                .iter()
                .find(|(prefix, _)| prefix.is_prefix_of(*scope))
                .map(|(_, token)| *token)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(text: &str, name: &str) -> Vec<(String, Token)> {
        let lines = highlight(text, name).expect("a grammar");
        text.lines()
            .zip(lines)
            .flat_map(|(line, runs)| {
                runs.into_iter()
                    .map(|(range, token)| (line[range].to_owned(), token))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn code_is_split_into_classes() {
        let found = tokens("// hi\nfn main() { let x = \"s\"; 42 }\n", "main.rs");
        assert!(
            found.contains(&("// hi".into(), Token::Comment)),
            "{found:?}"
        );
        assert!(found.contains(&("fn".into(), Token::Keyword)), "{found:?}");
        assert!(
            found.contains(&("main".into(), Token::Function)),
            "{found:?}"
        );
        assert!(
            found.contains(&("\"s\"".into(), Token::String)),
            "{found:?}"
        );
        assert!(found.contains(&("42".into(), Token::Number)), "{found:?}");
    }

    #[test]
    fn grammars_are_found_by_name_and_first_line() {
        assert!(highlight("all:\n\techo hi\n", "Makefile").is_some());
        assert!(highlight("#!/bin/sh\necho hi\n", "run").is_some());
        assert!(highlight("[a]\nb = 1\n", "Cargo.toml").is_some());
        assert!(highlight("just words", "notes.unknown-ext").is_none());
    }

    #[test]
    fn runs_never_cover_the_line_break() {
        let text = "# Title\r\nbody\n";
        let lines = highlight(text, "x.md").unwrap();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].iter().all(|(r, _)| r.end <= "# Title".len()));
        assert!(lines[0].iter().any(|(_, t)| *t == Token::Heading));
    }
}
