//! Editable text with a line index, and the LaTeX structure the source editor needs. No UI types.

use std::{collections::HashMap, ops::Range};

/// One contiguous source change in UTF-16 offsets, the unit the editing session accepts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub from: usize,
    pub to: usize,
    pub replacement: String,
}

pub struct Buffer {
    text: String,
    /// Byte offset at which each line starts. Never empty.
    starts: Vec<usize>,
    newline: &'static str,
    revision: u64,
}

fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(at, _)| at + 1))
        .collect()
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

impl Buffer {
    pub fn new(text: String) -> Self {
        Self {
            starts: line_starts(&text),
            newline: if text.contains("\r\n") { "\r\n" } else { "\n" },
            text,
            revision: 0,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Changes on every edit, so derived data can be cached against it.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn newline(&self) -> &'static str {
        self.newline
    }

    pub fn line_count(&self) -> usize {
        self.starts.len()
    }

    pub fn line_of(&self, offset: usize) -> usize {
        self.starts.partition_point(|start| *start <= offset) - 1
    }

    /// Byte range of a line without its line ending.
    pub fn line_range(&self, line: usize) -> Range<usize> {
        let start = self.starts[line];
        let Some(next) = self.starts.get(line + 1) else {
            return start..self.text.len();
        };
        let end = next - 1;
        let carriage = end > start && self.text.as_bytes()[end - 1] == b'\r';
        start..end - usize::from(carriage)
    }

    pub fn line(&self, line: usize) -> &str {
        &self.text[self.line_range(line)]
    }

    /// Applies sorted, non-overlapping byte edits as one change covering all of them.
    pub fn apply(&mut self, edits: &[(Range<usize>, String)]) -> Option<Change> {
        let start = edits.first()?.0.start;
        let end = edits.last()?.0.end;
        let mut replacement = String::new();
        let mut cursor = start;
        for (range, text) in edits {
            replacement.push_str(&self.text[cursor..range.start]);
            replacement.push_str(text);
            cursor = range.end;
        }
        if self.text[start..end] == replacement {
            return None;
        }
        let from = utf16_len(&self.text[..start]);
        let to = from + utf16_len(&self.text[start..end]);
        self.text.replace_range(start..end, &replacement);

        let first = self.starts.partition_point(|at| *at <= start);
        let last = self.starts.partition_point(|at| *at <= end);
        let added: Vec<usize> = replacement
            .match_indices('\n')
            .map(|(at, _)| start + at + 1)
            .collect();
        let shifted = first + added.len();
        self.starts.splice(first..last, added);
        for at in &mut self.starts[shifted..] {
            *at = *at - end + start + replacement.len();
        }
        self.revision += 1;
        Some(Change {
            from,
            to,
            replacement,
        })
    }

    /// Adopts text accepted elsewhere. Returns the replaced byte range and its new length, so
    /// carets outside the changed region can stay where they are.
    pub fn adopt(&mut self, text: &str) -> Option<(Range<usize>, usize)> {
        if self.text == text {
            return None;
        }
        let limit = self.text.len().min(text.len());
        let (old, new) = (self.text.as_bytes(), text.as_bytes());
        let mut start = (0..limit).take_while(|at| old[*at] == new[*at]).count();
        while !self.text.is_char_boundary(start) || !text.is_char_boundary(start) {
            start -= 1;
        }
        let mut tail = (0..limit - start)
            .take_while(|at| old[old.len() - 1 - at] == new[new.len() - 1 - at])
            .count();
        while !self.text.is_char_boundary(old.len() - tail)
            || !text.is_char_boundary(new.len() - tail)
        {
            tail -= 1;
        }
        let range = start..old.len() - tail;
        let length = new.len() - tail - start;
        self.apply(&[(range.clone(), text[start..start + length].to_owned())]);
        Some((range, length))
    }
}

/// The part of a line before an unescaped `%`.
pub fn strip_comment(line: &str) -> &str {
    let mut escaped = false;
    for (at, byte) in line.bytes().enumerate() {
        match byte {
            b'%' if !escaped => return &line[..at],
            b'\\' => escaped = !escaped,
            _ => escaped = false,
        }
    }
    line
}

struct EnvToken<'a> {
    begin: bool,
    name: &'a str,
    span: Range<usize>,
}

/// `\begin{name}` and `\end{name}` in a line whose comment is already removed.
fn env_tokens(line: &str) -> impl Iterator<Item = EnvToken<'_>> {
    line.match_indices('\\').filter_map(|(at, _)| {
        let rest = &line[at + 1..];
        let (begin, after) = match rest.strip_prefix("begin") {
            Some(after) => (true, after),
            None => (false, rest.strip_prefix("end")?),
        };
        let body = after.trim_start().strip_prefix('{')?;
        let close = body.find(['{', '}'])?;
        if body.as_bytes()[close] != b'}' {
            return None;
        }
        let end = line.len() - body.len() + close + 1;
        Some(EnvToken {
            begin,
            name: &body[..close],
            span: at..end,
        })
    })
}

/// Lines strictly between `first` and `last` are hidden when the fold is closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fold {
    pub first: usize,
    pub last: usize,
}

#[derive(Default)]
pub struct Structure {
    /// At most one fold per line, ordered by line.
    pub folds: Vec<Fold>,
    /// Matching `\begin` and `\end` spans.
    pub environments: Vec<(Range<usize>, Range<usize>)>,
}

impl Structure {
    /// One pass over the document: matching per environment name, and per brace.
    pub fn parse(buffer: &Buffer) -> Self {
        let mut open: HashMap<&str, Vec<(usize, Range<usize>)>> = HashMap::new();
        let mut braces: Vec<usize> = Vec::new();
        let mut env_folds: HashMap<usize, (usize, usize)> = HashMap::new();
        let mut brace_folds: HashMap<usize, usize> = HashMap::new();
        let mut environments = Vec::new();
        for line in 0..buffer.line_count() {
            let start = buffer.line_range(line).start;
            let text = strip_comment(buffer.line(line));
            for token in env_tokens(text) {
                let span = start + token.span.start..start + token.span.end;
                if token.begin {
                    open.entry(token.name).or_default().push((line, span));
                } else if let Some((first, begin)) = open.get_mut(token.name).and_then(Vec::pop) {
                    if line > first {
                        // The first \begin on a line owns its fold.
                        let entry = env_folds.entry(first).or_insert((begin.start, line));
                        if begin.start <= entry.0 {
                            *entry = (begin.start, line);
                        }
                    }
                    environments.push((begin, span));
                }
            }
            let mut skip = false;
            for byte in text.bytes() {
                match byte {
                    _ if skip => skip = false,
                    b'\\' => skip = true,
                    b'{' => braces.push(line),
                    b'}' => {
                        if let Some(first) = braces.pop()
                            && first < line
                        {
                            // The outermost brace closes last, so the latest write wins.
                            brace_folds.insert(first, line);
                        }
                    }
                    _ => {}
                }
            }
        }
        for (first, (_, last)) in env_folds {
            brace_folds.insert(first, last);
        }
        let mut folds: Vec<Fold> = brace_folds
            .into_iter()
            .filter(|(first, last)| last - first > 1)
            .map(|(first, last)| Fold { first, last })
            .collect();
        folds.sort_unstable_by_key(|fold| fold.first);
        Self {
            folds,
            environments,
        }
    }

    pub fn fold_at(&self, line: usize) -> Option<Fold> {
        self.folds
            .binary_search_by_key(&line, |fold| fold.first)
            .ok()
            .map(|at| self.folds[at])
    }
}

const INDENT: usize = 2;

/// Leading spaces for a line holding `current`, placed after `line`.
pub fn indent_after(buffer: &Buffer, line: usize, current: &str) -> usize {
    let Some(previous) = (0..=line)
        .rev()
        .map(|at| buffer.line(at))
        .find(|text| !strip_comment(text).trim().is_empty())
    else {
        return 0;
    };
    let width = previous.len() - previous.trim_start_matches([' ', '\t']).len();
    let current = strip_comment(current).trim();
    if current.starts_with("\\end") || current.starts_with('}') {
        return width.saturating_sub(INDENT);
    }
    let depth: isize = env_tokens(strip_comment(previous))
        .map(|token| if token.begin { 1 } else { -1 })
        .sum();
    width + INDENT * depth.max(0) as usize
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionKind {
    Command,
    Environment,
    Citation,
    Reference,
}

const CITATIONS: &[&str] = &[
    "cite",
    "citep",
    "citet",
    "citealp",
    "citeauthor",
    "citeyear",
    "parencite",
    "textcite",
    "autocite",
    "footcite",
    "nocite",
    "citealt",
    "Cite",
];
const REFERENCES: &[&str] = &[
    "ref", "eqref", "pageref", "autoref", "nameref", "vref", "cref", "Cref", "label",
];

/// What can be completed at the end of `before`, and the byte at which the typed part starts.
pub fn completion_at(before: &str) -> Option<(CompletionKind, usize)> {
    if strip_comment(before).len() != before.len() {
        return None;
    }
    if let Some(open) = before.rfind(['{', '}'])
        && before.as_bytes()[open] == b'{'
    {
        let field = &before[open + 1..];
        let mut head = before[..open].trim_end();
        while let Some(options) = head.strip_suffix(']') {
            head = &options[..options.rfind('[')?];
        }
        let head = head.trim_end_matches('*');
        let name = head.trim_end_matches(|c: char| c.is_ascii_alphabetic());
        if name.ends_with('\\') {
            let command = &head[name.len()..];
            let kind = if CITATIONS.contains(&command) {
                Some(CompletionKind::Citation)
            } else if REFERENCES.contains(&command) {
                Some(CompletionKind::Reference)
            } else {
                None
            };
            if let Some(kind) = kind {
                let typed = field[field.rfind(',').map_or(0, |at| at + 1)..].trim_start();
                return Some((kind, before.len() - typed.len()));
            }
            if matches!(command, "begin" | "end")
                && field.chars().all(|c| c.is_ascii_alphabetic() || c == '*')
            {
                return Some((CompletionKind::Environment, open + 1));
            }
        }
    }
    let head = before.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let slashes = head.len() - head.trim_end_matches('\\').len();
    (slashes % 2 == 1).then_some((CompletionKind::Command, head.len()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Plain,
    Command,
    Delimiter,
    Comment,
}

/// Contiguous styled spans covering the whole line.
pub fn highlight(line: &str) -> Vec<(Range<usize>, Style)> {
    let mut spans: Vec<(Range<usize>, Style)> = Vec::new();
    let mut push = |range: Range<usize>, style: Style| match spans.last_mut() {
        Some((last, same)) if *same == style => last.end = range.end,
        _ => spans.push((range, style)),
    };
    let code = strip_comment(line).len();
    let mut at = 0;
    while at < code {
        let c = line[at..].chars().next().unwrap_or_default();
        let mut end = at + c.len_utf8();
        let style = match c {
            '\\' => {
                let name = line[end..code]
                    .find(|c: char| !c.is_ascii_alphabetic() && c != '@')
                    .unwrap_or(code - end);
                end += if name == 0 {
                    line[end..code].chars().next().map_or(0, char::len_utf8)
                } else {
                    name
                };
                Style::Command
            }
            '{' | '}' | '[' | ']' | '$' | '&' => Style::Delimiter,
            _ => Style::Plain,
        };
        push(at..end, style);
        at = end;
    }
    if code < line.len() {
        push(code..line.len(), Style::Comment);
    }
    spans
}

/// The bracket matching the one touching `offset`, as two byte offsets.
pub fn matching_bracket(text: &str, offset: usize) -> Option<(usize, usize)> {
    const PAIRS: [(u8, u8); 3] = [(b'{', b'}'), (b'[', b']'), (b'(', b')')];
    // shortcut: gives up past this distance, raise it if long groups need matching.
    const LIMIT: usize = 20_000;
    let bytes = text.as_bytes();
    let escaped = |at: usize| {
        bytes[..at]
            .iter()
            .rev()
            .take_while(|b| **b == b'\\')
            .count()
            % 2
            == 1
    };
    let candidates = [offset.checked_sub(1), Some(offset)];
    for at in candidates.into_iter().flatten() {
        let Some(byte) = bytes.get(at) else { continue };
        for (open, close) in PAIRS {
            if (*byte != open && *byte != close) || escaped(at) {
                continue;
            }
            let mut depth = 0i32;
            let mut visit = |position: usize| {
                if bytes[position] == open && !escaped(position) {
                    depth += 1;
                } else if bytes[position] == close && !escaped(position) {
                    depth -= 1;
                }
                depth == 0
            };
            let found = if *byte == open {
                (at..bytes.len().min(at + LIMIT)).find(|p| visit(*p))
            } else {
                (at.saturating_sub(LIMIT)..=at).rev().find(|p| visit(*p))
            };
            return found.map(|other| (at, other));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(buffer: &Buffer) {
        assert_eq!(buffer.starts, line_starts(&buffer.text));
    }

    #[test]
    fn edits_keep_the_line_index_and_report_utf16_offsets() {
        let mut buffer = Buffer::new("a😀b\nsecond\nthird".into());
        let change = buffer.apply(&[(5..6, "x\ny\n".into())]).unwrap();
        assert_eq!((change.from, change.to), (3, 4));
        check(&buffer);
        assert_eq!(buffer.text(), "a😀x\ny\n\nsecond\nthird");
        buffer.apply(&[(0..9, String::new())]).unwrap();
        check(&buffer);
        assert_eq!(buffer.text(), "\nsecond\nthird");
    }

    #[test]
    fn several_carets_become_one_covering_change() {
        let mut buffer = Buffer::new("one\ntwo\nthree\nfour".into());
        let change = buffer
            .apply(&[(0..0, "%".into()), (4..4, "%".into()), (8..9, "\n".into())])
            .unwrap();
        assert_eq!((change.from, change.to), (0, 9));
        assert_eq!(change.replacement, "%one\n%two\n\n");
        assert_eq!(buffer.text(), "%one\n%two\n\nhree\nfour");
        check(&buffer);
        assert!(buffer.apply(&[(0..1, "%".into())]).is_none());
    }

    #[test]
    fn carriage_returns_stay_out_of_lines_and_survive_edits() {
        let mut buffer = Buffer::new("one\r\ntwo\r\n".into());
        assert_eq!(buffer.newline(), "\r\n");
        assert_eq!(
            (buffer.line(0), buffer.line(1), buffer.line(2)),
            ("one", "two", "")
        );
        buffer.apply(&[(3..3, "!".into())]);
        assert_eq!(buffer.text(), "one!\r\ntwo\r\n");
        check(&buffer);
    }

    #[test]
    fn adopting_text_reports_only_the_changed_region() {
        let mut buffer = Buffer::new("préfix é suffix".into());
        // é and è share their first byte, so the change must widen to the whole character.
        let (range, length) = buffer.adopt("préfix è suffix").unwrap();
        assert_eq!((range, length), (8..10, 2));
        assert_eq!(buffer.text(), "préfix è suffix");
        assert!(buffer.adopt("préfix è suffix").is_none());
        buffer.adopt("aaa").unwrap();
        buffer.adopt("aaaa\n").unwrap();
        assert_eq!(buffer.text(), "aaaa\n");
        check(&buffer);
    }

    #[test]
    fn structure_matches_nested_environments_and_ignores_comments() {
        let text = "\\begin{a}\n\\begin{a}\n% \\end{a}\nx\n\\end{a}\ny\n\\end{a}\n\\foo{\n\\}\n}\n";
        let buffer = Buffer::new(text.into());
        let structure = Structure::parse(&buffer);
        let folds: Vec<_> = structure.folds.iter().map(|f| (f.first, f.last)).collect();
        assert_eq!(folds, [(0, 6), (1, 4), (7, 9)]);
        assert_eq!(structure.environments.len(), 2);
        assert_eq!(structure.fold_at(7), Some(Fold { first: 7, last: 9 }));
        assert_eq!(structure.fold_at(3), None);
        Structure::parse(&Buffer::new("\\end{a}\n}\n\\begin{b".into()));
    }

    #[test]
    fn indentation_follows_environments() {
        let buffer = Buffer::new("  \\begin{itemize}\n\n% note\n".into());
        assert_eq!(indent_after(&buffer, 2, "\\item"), 4);
        assert_eq!(indent_after(&buffer, 2, "\\end{itemize}"), 0);
        assert_eq!(indent_after(&Buffer::new(String::new()), 0, "x"), 0);
    }

    #[test]
    fn completion_knows_its_context() {
        use CompletionKind::*;
        let at = completion_at;
        assert_eq!(at("see \\cite[p. 2]{knuth, la"), Some((Citation, 23)));
        assert_eq!(at("\\eqref{eq:"), Some((Reference, 7)));
        assert_eq!(at("\\begin{ali"), Some((Environment, 7)));
        assert_eq!(at("\\textbf{\\al"), Some((Command, 9)));
        assert_eq!(at("\\"), Some((Command, 1)));
        assert_eq!(at("line\\\\"), None);
        assert_eq!(at("% \\cite{"), None);
        assert_eq!(at("plain"), None);
    }

    #[test]
    fn highlighting_covers_every_byte_once() {
        for line in ["\\é a_1", "50\\% of {x} % é", "", "\\", "$\\alpha$"] {
            let spans = highlight(line);
            let mut end = 0;
            for (range, _) in &spans {
                assert_eq!(range.start, end);
                assert!(line.is_char_boundary(range.end));
                end = range.end;
            }
            assert_eq!(end, line.len());
        }
        assert_eq!(highlight("a % b").last().unwrap().1, Style::Comment);
    }

    #[test]
    fn brackets_match_both_ways_and_skip_escapes() {
        let text = "{a\\}(b)}";
        assert_eq!(matching_bracket(text, 0), Some((0, 7)));
        assert_eq!(matching_bracket(text, 8), Some((7, 0)));
        assert_eq!(matching_bracket(text, 4), Some((4, 6)));
        assert_eq!(matching_bracket("{", 0), None);
    }
}
