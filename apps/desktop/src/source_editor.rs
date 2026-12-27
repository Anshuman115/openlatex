//! LaTeX source editor. Only visible lines are laid out, so cost does not grow with the document.

use crate::{
    buffer::{
        Buffer, Change, CompletionKind, Fold, Structure, Style, completion_at, highlight,
        indent_after, matching_bracket,
    },
    completions::{COMMANDS, ENVIRONMENTS, SNIPPETS},
    theme::Palette,
};
use eframe::egui::{
    self, Align, Event, FontId, Galley, Id, ImeEvent, Key, Modifiers, Pos2, Rect, Sense, Ui, Vec2,
    pos2,
    text::{CCursor, CCursorRange, LayoutJob, TextFormat},
    vec2,
};
use regex::{Regex, RegexBuilder};
use std::{ops::Range, sync::Arc};
use unicode_segmentation::UnicodeSegmentation;

/// Typing with shorter pauses than this is undone in one step.
const TYPING_GROUP_SECONDS: f64 = 0.75;
/// Longer documents expose only the lines around the visible page to assistive technology.
const FULL_ACCESSIBLE_LINES: usize = 2000;
const MAX_COMPLETIONS: usize = 200;

pub enum Action {
    Change { change: Change, group: String },
    Undo,
    Redo,
    Save,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Caret {
    anchor: usize,
    head: usize,
    /// Column kept while moving vertically through shorter lines, in characters.
    goal: Option<usize>,
}

impl Caret {
    fn at(offset: usize) -> Self {
        Self::span(offset, offset)
    }
    fn span(anchor: usize, head: usize) -> Self {
        Self {
            anchor,
            head,
            goal: None,
        }
    }
    fn range(self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }
    fn is_empty(self) -> bool {
        self.anchor == self.head
    }
}

/// A replacement and where the selection ends up, relative to the start of the new text.
struct Edit {
    range: Range<usize>,
    text: String,
    anchor: usize,
    head: usize,
}

impl Edit {
    fn insert(range: Range<usize>, text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            range,
            anchor: text.len(),
            head: text.len(),
            text,
        }
    }
}

struct Suggestion {
    label: String,
    detail: &'static str,
    snippet: Option<usize>,
}

struct Completion {
    from: usize,
    items: Vec<Suggestion>,
    selected: usize,
}

#[derive(Default)]
struct Find {
    open: bool,
    focus: bool,
    query: String,
    replacement: String,
    match_case: bool,
    whole_word: bool,
    regex: bool,
    matches: Vec<Range<usize>>,
    error: Option<String>,
    /// Buffer revision and settings the matches belong to.
    key: Option<(u64, String, bool, bool, bool)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reveal {
    Nearest,
    Center,
}

pub struct SourceEditor {
    buffer: Buffer,
    /// The main caret is last.
    carets: Vec<Caret>,
    structure: Structure,
    structure_revision: Option<u64>,
    /// Line starts of closed folds.
    closed: Vec<usize>,
    /// Remaining snippet stops.
    stops: Vec<Vec<usize>>,
    completion: Option<Completion>,
    references: Vec<String>,
    find: Find,
    preedit: String,
    reveal: Option<Reveal>,
    take_focus: bool,
    content_width: f32,
    page_rows: usize,
    drag_anchor: Option<usize>,
    group_prefix: String,
    group: u64,
    typed_at: Option<f64>,
    /// End of the last change made elsewhere, such as an undo.
    changed_at: Option<usize>,
    pub read_only: bool,
}

pub fn next_grapheme(text: &str, offset: usize) -> usize {
    // A line ending counts as one step even when it is two bytes.
    let end = text.len().min(offset + 256);
    let end = (end..=text.len()).find(|at| text.is_char_boundary(*at));
    let window = &text[offset..end.unwrap_or(text.len())];
    offset + window.graphemes(true).next().map_or(0, str::len)
}

pub fn previous_grapheme(text: &str, offset: usize) -> usize {
    let start = offset.saturating_sub(256);
    let start = (start..=offset).find(|at| text.is_char_boundary(*at));
    let window = &text[start.unwrap_or(0)..offset];
    offset - window.graphemes(true).next_back().map_or(0, str::len)
}

fn class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

pub fn next_word(text: &str, offset: usize) -> usize {
    let rest = &text[offset..];
    let body = rest.trim_start();
    let Some(first) = body.chars().next() else {
        return text.len();
    };
    let kind = class(first);
    let length = body.find(|c| class(c) != kind).unwrap_or(body.len());
    text.len() - body.len() + length
}

pub fn previous_word(text: &str, offset: usize) -> usize {
    let body = text[..offset].trim_end();
    let Some(last) = body.chars().next_back() else {
        return 0;
    };
    let kind = class(last);
    body.trim_end_matches(|c| class(c) == kind).len()
}

pub fn word_at(text: &str, offset: usize) -> Range<usize> {
    let after = text[offset..].chars().next().filter(|c| *c != '\n');
    let before = text[..offset].chars().next_back().filter(|c| *c != '\n');
    let kind = match (before.map(class), after.map(class)) {
        (Some(1), _) | (_, Some(1)) => 1,
        (_, Some(kind)) | (Some(kind), None) => kind,
        (None, None) => return offset..offset,
    };
    let inside = |c: char| class(c) == kind && c != '\n';
    let start = text[..offset].trim_end_matches(inside).len();
    let end = text.len() - text[offset..].trim_start_matches(inside).len();
    start..end
}

fn byte_at_column(line: &str, column: usize) -> usize {
    line.char_indices()
        .nth(column)
        .map_or(line.len(), |(at, _)| at)
}

/// Where `offset` lands after sorted, non-overlapping edits.
fn map_offset(edits: &[(Range<usize>, String)], offset: usize) -> usize {
    let mut mapped = offset;
    for (range, text) in edits {
        if range.start >= offset && !(range.is_empty() && range.start == offset) {
            break;
        }
        if range.end > offset {
            return mapped - (offset - range.start) + text.len();
        }
        mapped = mapped + text.len() - range.len();
    }
    mapped
}

impl SourceEditor {
    pub fn new(text: String) -> Self {
        let mut random = [0u8; 8];
        // The prefix only separates undo groups of different editors, so a fallback is harmless.
        let _ = getrandom::fill(&mut random);
        Self {
            buffer: Buffer::new(text),
            carets: vec![Caret::at(0)],
            structure: Structure::default(),
            structure_revision: None,
            closed: Vec::new(),
            stops: Vec::new(),
            completion: None,
            references: Vec::new(),
            find: Find::default(),
            preedit: String::new(),
            reveal: None,
            take_focus: false,
            content_width: 0.0,
            page_rows: 1,
            drag_anchor: None,
            group_prefix: format!("source:{:016x}", u64::from_ne_bytes(random)),
            group: 0,
            typed_at: None,
            changed_at: None,
            read_only: false,
        }
    }

    pub fn text(&self) -> &str {
        self.buffer.text()
    }

    /// Labels offered inside `\ref` and similar commands.
    pub fn set_references(&mut self, references: Vec<String>) {
        self.references = references;
    }

    /// Shows text accepted elsewhere, keeping carets outside the changed region in place.
    pub fn adopt(&mut self, text: &str) {
        let Some((range, length)) = self.buffer.adopt(text) else {
            return;
        };
        self.changed_at = Some(range.start + length);
        let edits = [(range, " ".repeat(length))];
        self.remap(&edits);
        for caret in &mut self.carets {
            *caret = Caret::span(
                map_offset(&edits, caret.anchor),
                map_offset(&edits, caret.head),
            );
        }
        self.settle();
        self.typed_at = None;
        self.completion = None;
    }

    pub fn revision(&self) -> u64 {
        self.buffer.revision()
    }

    pub fn newline(&self) -> &'static str {
        self.buffer.newline()
    }

    pub fn take_changed_at(&mut self) -> Option<usize> {
        self.changed_at.take()
    }

    /// Applies sorted edits made in the Visual editor to the shared text.
    pub fn apply_visual(
        &mut self,
        edits: &[(Range<usize>, String)],
        group: String,
    ) -> Option<Action> {
        let change = self.buffer.apply(edits)?;
        self.remap(edits);
        for caret in &mut self.carets {
            *caret = Caret::at(map_offset(edits, caret.head));
        }
        self.settle();
        self.typed_at = None;
        self.completion = None;
        Some(Action::Change { change, group })
    }

    pub fn select(&mut self, range: Range<usize>) {
        let limit = |at: usize| {
            let at = at.min(self.buffer.text().len());
            (0..=at)
                .rev()
                .find(|at| self.buffer.text().is_char_boundary(*at))
                .unwrap_or(0)
        };
        self.carets = vec![Caret::span(limit(range.start), limit(range.end))];
        self.moved(Reveal::Center);
        self.take_focus = true;
    }

    pub fn go_to_line(&mut self, line: usize) {
        let line = line.clamp(1, self.buffer.line_count()) - 1;
        let start = self.buffer.line_range(line).start;
        self.select(start..start);
    }

    fn main(&self) -> Caret {
        self.carets[self.carets.len() - 1]
    }

    fn structure(&mut self) -> &Structure {
        if self.structure_revision != Some(self.buffer.revision()) {
            self.structure = Structure::parse(&self.buffer);
            self.structure_revision = Some(self.buffer.revision());
        }
        &self.structure
    }

    fn closed_folds(&mut self) -> Vec<Fold> {
        if self.closed.is_empty() {
            return Vec::new();
        }
        self.structure();
        let mut folds: Vec<Fold> = self
            .closed
            .iter()
            .filter_map(|start| self.structure.fold_at(self.buffer.line_of(*start)))
            .collect();
        folds.sort_unstable_by_key(|fold| fold.first);
        folds.dedup();
        folds
    }

    /// Opens folds hiding a caret, merges overlapping carets, and asks for the caret to be shown.
    fn moved(&mut self, reveal: Reveal) {
        self.settle();
        self.typed_at = None;
        self.completion = None;
        self.reveal = Some(reveal);
    }

    fn settle(&mut self) {
        let main = self.main();
        let mut sorted = self.carets.clone();
        sorted.sort_unstable_by_key(|caret| (caret.range().start, caret.range().end));
        let mut merged: Vec<Caret> = Vec::with_capacity(sorted.len());
        let mut main_at = 0;
        for caret in sorted {
            match merged.last_mut() {
                Some(last)
                    if caret.range().start < last.range().end
                        || caret.range().start == last.range().start
                            && (caret.is_empty() || last.is_empty()) =>
                {
                    let end = last.range().end.max(caret.range().end);
                    let start = last.range().start;
                    *last = if caret.head < caret.anchor {
                        Caret::span(end, start)
                    } else {
                        Caret::span(start, end)
                    };
                }
                _ => merged.push(caret),
            }
            if caret == main {
                main_at = merged.len() - 1;
            }
        }
        if merged.len() == 1 && self.carets.len() == 1 {
            merged[0].goal = main.goal;
        }
        let last = merged.remove(main_at);
        merged.push(last);
        self.carets = merged;

        let folds = self.closed_folds();
        if !folds.is_empty() {
            let lines: Vec<usize> = self
                .carets
                .iter()
                .map(|caret| self.buffer.line_of(caret.head))
                .collect();
            let open: Vec<usize> = folds
                .iter()
                .filter(|fold| lines.iter().any(|at| fold.first < *at && *at < fold.last))
                .map(|fold| fold.first)
                .collect();
            let buffer = &self.buffer;
            self.closed
                .retain(|start| !open.contains(&buffer.line_of(*start)));
        }
    }

    fn remap(&mut self, edits: &[(Range<usize>, String)]) {
        for offset in self
            .closed
            .iter_mut()
            .chain(self.stops.iter_mut().flatten())
        {
            *offset = map_offset(edits, *offset);
        }
        let limit = self.buffer.text().len();
        self.closed.retain(|start| *start <= limit);
    }

    fn new_group(&mut self) -> String {
        self.group += 1;
        format!("{}:{}", self.group_prefix, self.group)
    }

    /// Applies one replacement per caret, in the order of `self.carets`, as a single undo step.
    fn edit(&mut self, edits: Vec<Edit>, typed: Option<f64>, out: &mut Vec<Action>) {
        if self.read_only || edits.is_empty() {
            return;
        }
        let count = edits.len();
        let mut order: Vec<(usize, Edit)> = edits.into_iter().enumerate().collect();
        order.sort_by_key(|(_, edit)| (edit.range.start, edit.range.end));
        let mut end = 0;
        order.retain(|(_, edit)| {
            let keep = edit.range.start >= end;
            if keep {
                end = edit.range.end;
            }
            keep
        });
        let mut carets = Vec::with_capacity(order.len());
        let mut raw = Vec::with_capacity(order.len());
        let (mut grown, mut shrunk) = (0, 0);
        for (index, edit) in order {
            let base = edit.range.start + grown - shrunk;
            carets.push((index, Caret::span(base + edit.anchor, base + edit.head)));
            grown += edit.text.len();
            shrunk += edit.range.len();
            raw.push((edit.range, edit.text));
        }
        let Some(change) = self.buffer.apply(&raw) else {
            return;
        };
        self.remap(&raw);
        carets.sort_unstable_by_key(|(index, _)| (*index == count - 1, *index));
        self.carets = carets.into_iter().map(|(_, caret)| caret).collect();
        self.settle();
        self.reveal = Some(Reveal::Nearest);

        let continues = typed
            .zip(self.typed_at)
            .is_some_and(|(now, last)| now - last <= TYPING_GROUP_SECONDS);
        if !continues {
            self.group += 1;
        }
        self.typed_at = typed;
        out.push(Action::Change {
            change,
            group: format!("{}:{}", self.group_prefix, self.group),
        });
    }

    fn edit_each(
        &mut self,
        typed: Option<f64>,
        out: &mut Vec<Action>,
        make: impl Fn(&Buffer, Caret) -> Edit,
    ) {
        let edits = self
            .carets
            .iter()
            .map(|caret| make(&self.buffer, *caret))
            .collect();
        self.edit(edits, typed, out);
    }

    fn insert(&mut self, text: &str, typed: Option<f64>, out: &mut Vec<Action>) {
        let text = if text.contains('\n') || text.contains('\r') {
            text.replace("\r\n", "\n")
                .replace('\r', "\n")
                .replace('\n', self.buffer.newline())
        } else {
            text.to_owned()
        };
        self.edit_each(typed, out, |_, caret| {
            Edit::insert(caret.range(), text.as_str())
        });
        if typed.is_some() {
            self.reindent_closing(out);
            self.suggest(false);
        }
    }

    /// Pulls a freshly typed `}` or `\end` back to the indentation of its opening line.
    fn reindent_closing(&mut self, out: &mut Vec<Action>) {
        let caret = self.main();
        let line = self.buffer.line_of(caret.head);
        let range = self.buffer.line_range(line);
        let before = &self.buffer.text()[range.start..caret.head];
        let body = before.trim_start();
        if self.carets.len() != 1 || line == 0 || !(body == "}" || body == "\\end") {
            return;
        }
        let current = before.len() - body.len();
        let wanted = indent_after(&self.buffer, line - 1, body);
        if wanted < current {
            let text = " ".repeat(wanted) + body;
            let typed = self.typed_at;
            self.edit(
                vec![Edit::insert(range.start..caret.head, text)],
                typed,
                out,
            );
        }
    }

    fn move_carets(&mut self, extend: bool, to: impl Fn(&Buffer, Caret) -> (usize, Option<usize>)) {
        for caret in &mut self.carets {
            let (head, goal) = to(&self.buffer, *caret);
            caret.head = head;
            caret.goal = goal;
            if !extend {
                caret.anchor = head;
            }
        }
        self.stops.clear();
        self.moved(Reveal::Nearest);
    }

    fn move_rows(&mut self, extend: bool, rows: isize) {
        let folds = self.closed_folds();
        let hidden = |line: usize| folds.iter().any(|f| f.first < line && line < f.last);
        self.move_carets(extend, |buffer, caret| {
            let line = buffer.line_of(caret.head);
            let range = buffer.line_range(line);
            let goal = caret.goal.unwrap_or_else(|| {
                buffer.text()[range.start..caret.head.min(range.end)]
                    .chars()
                    .count()
            });
            let mut target = line;
            for _ in 0..rows.unsigned_abs() {
                let mut next = target;
                loop {
                    let Some(step) = next.checked_add_signed(rows.signum()) else {
                        return (0, Some(goal));
                    };
                    if step >= buffer.line_count() {
                        if target == line {
                            return (buffer.text().len(), Some(goal));
                        }
                        break;
                    }
                    next = step;
                    if !hidden(next) {
                        target = next;
                        break;
                    }
                }
            }
            let range = buffer.line_range(target);
            let column = byte_at_column(&buffer.text()[range.clone()], goal);
            (range.start + column, Some(goal))
        });
    }

    /// Lines touched by any selection, without repeats.
    fn selected_lines(&self) -> Vec<usize> {
        let mut lines: Vec<usize> = self
            .carets
            .iter()
            .flat_map(|caret| {
                let range = caret.range();
                let first = self.buffer.line_of(range.start);
                let mut last = self.buffer.line_of(range.end);
                // A selection ending at a line start does not include that line.
                if last > first && self.buffer.line_range(last).start == range.end {
                    last -= 1;
                }
                first..=last
            })
            .collect();
        lines.sort_unstable();
        lines.dedup();
        lines
    }

    /// Edits line prefixes while leaving selections on the same text.
    fn edit_lines(&mut self, edits: Vec<(Range<usize>, String)>, out: &mut Vec<Action>) {
        if self.read_only || edits.is_empty() {
            return;
        }
        let Some(change) = self.buffer.apply(&edits) else {
            return;
        };
        self.remap(&edits);
        for caret in &mut self.carets {
            *caret = Caret::span(
                map_offset(&edits, caret.anchor),
                map_offset(&edits, caret.head),
            );
        }
        self.settle();
        self.typed_at = None;
        self.reveal = Some(Reveal::Nearest);
        let group = self.new_group();
        out.push(Action::Change { change, group });
    }

    fn indent(&mut self, deeper: bool, out: &mut Vec<Action>) {
        let edits = self
            .selected_lines()
            .into_iter()
            .filter_map(|line| {
                let start = self.buffer.line_range(line).start;
                let text = self.buffer.line(line);
                if deeper {
                    return (!text.is_empty()).then(|| (start..start, "  ".to_owned()));
                }
                let width = if text.starts_with('\t') {
                    1
                } else {
                    text.bytes().take(2).take_while(|b| *b == b' ').count()
                };
                (width > 0).then(|| (start..start + width, String::new()))
            })
            .collect();
        self.edit_lines(edits, out);
    }

    fn toggle_comment(&mut self, out: &mut Vec<Action>) {
        let lines: Vec<usize> = self
            .selected_lines()
            .into_iter()
            .filter(|line| !self.buffer.line(*line).trim().is_empty())
            .collect();
        let commented = lines
            .iter()
            .all(|line| self.buffer.line(*line).trim_start().starts_with('%'));
        let edits = lines
            .into_iter()
            .map(|line| {
                let text = self.buffer.line(line);
                let at = self.buffer.line_range(line).start + text.len() - text.trim_start().len();
                if !commented {
                    return (at..at, "% ".to_owned());
                }
                let space = text.trim_start().starts_with("% ");
                (at..at + 1 + usize::from(space), String::new())
            })
            .collect();
        self.edit_lines(edits, out);
    }

    /// Moves or copies the lines of the main selection by one line.
    fn shift_lines(&mut self, down: bool, copy: bool, out: &mut Vec<Action>) {
        let caret = self.main();
        let first = self.buffer.line_of(caret.range().start);
        let last = self.buffer.line_of(caret.range().end);
        let start = self.buffer.line_range(first).start;
        let end = self.buffer.line_range(last).end;
        let block = self.buffer.text()[start..end].to_owned();
        let newline = self.buffer.newline();
        let (range, text, base) = if copy {
            let text = format!("{block}{newline}{block}");
            let base = if down { block.len() + newline.len() } else { 0 };
            (start..end, text, base)
        } else if down {
            if last + 1 >= self.buffer.line_count() {
                return;
            }
            let next = self.buffer.line_range(last + 1);
            let moved = &self.buffer.text()[next.clone()];
            let base = moved.len() + newline.len();
            (start..next.end, format!("{moved}{newline}{block}"), base)
        } else {
            if first == 0 {
                return;
            }
            let previous = self.buffer.line_range(first - 1);
            let moved = &self.buffer.text()[previous.clone()];
            (previous.start..end, format!("{block}{newline}{moved}"), 0)
        };
        let edit = Edit {
            range,
            text,
            anchor: base + caret.anchor - start,
            head: base + caret.head - start,
        };
        self.carets = vec![caret];
        self.edit(vec![edit], None, out);
    }

    fn add_caret(&mut self, down: bool) {
        let mut added = Vec::new();
        for caret in &self.carets {
            let line = self.buffer.line_of(caret.head);
            let start = self.buffer.line_range(line).start;
            let column = self.buffer.text()[start..caret.head].chars().count();
            let Some(next) = line.checked_add_signed(if down { 1 } else { -1 }) else {
                continue;
            };
            if next < self.buffer.line_count() {
                let target = self.buffer.line_range(next).start;
                added.push(Caret::at(
                    target + byte_at_column(self.buffer.line(next), column),
                ));
            }
        }
        self.carets.extend(added);
        self.moved(Reveal::Nearest);
    }

    fn select_occurrence(&mut self, all: bool) {
        let main = self.main();
        if main.is_empty() {
            let word = word_at(self.buffer.text(), main.head);
            if let Some(last) = self.carets.last_mut() {
                *last = Caret::span(word.start, word.end);
            }
            if !all {
                self.moved(Reveal::Nearest);
                return;
            }
        }
        let range = self.main().range();
        if range.is_empty() {
            return;
        }
        let text = self.buffer.text();
        let needle = &text[range.clone()];
        let taken = |at: usize| self.carets.iter().any(|caret| caret.range().start == at);
        let mut found: Vec<Caret> = text[range.end..]
            .match_indices(needle)
            .map(|(at, _)| range.end + at)
            .chain(text[..range.start].match_indices(needle).map(|(at, _)| at))
            .filter(|at| !taken(*at))
            .take(if all { usize::MAX } else { 1 })
            .map(|at| Caret::span(at, at + needle.len()))
            .collect();
        self.carets.append(&mut found);
        self.moved(Reveal::Nearest);
    }

    fn suggest(&mut self, asked: bool) {
        self.completion = None;
        let caret = self.main();
        if self.carets.len() != 1 || !caret.is_empty() || self.read_only {
            return;
        }
        let start = self
            .buffer
            .line_range(self.buffer.line_of(caret.head))
            .start;
        let before = &self.buffer.text()[start..caret.head];
        let Some((kind, from)) = completion_at(before) else {
            return;
        };
        let typed = before[from..].to_lowercase();
        let mut items: Vec<Suggestion> = match kind {
            CompletionKind::Command => COMMANDS
                .iter()
                .map(|label| {
                    let snippet = SNIPPETS.iter().position(|(name, ..)| name == label);
                    Suggestion {
                        label: (*label).to_owned(),
                        detail: if snippet.is_some() {
                            "snippet"
                        } else {
                            "command"
                        },
                        snippet,
                    }
                })
                .collect(),
            CompletionKind::Environment => ENVIRONMENTS
                .iter()
                .map(|label| Suggestion {
                    label: (*label).to_owned(),
                    detail: "environment",
                    snippet: None,
                })
                .collect(),
            CompletionKind::Reference => self
                .references
                .iter()
                .map(|label| Suggestion {
                    label: label.clone(),
                    detail: "label",
                    snippet: None,
                })
                .collect(),
            // The parser does not read bibliography files yet, so there is nothing to offer.
            CompletionKind::Citation => Vec::new(),
        };
        items.retain(|item| item.label.to_lowercase().contains(&typed));
        items.sort_by_key(|item| {
            let label = item.label.to_lowercase();
            (!label.starts_with(&typed), label.len())
        });
        items.truncate(MAX_COMPLETIONS);
        let complete = items.len() == 1 && items[0].label == before[from..] && !asked;
        if !items.is_empty() && !complete {
            self.completion = Some(Completion {
                from: start + from,
                items,
                selected: 0,
            });
        }
    }

    fn accept_completion(&mut self, out: &mut Vec<Action>) {
        let Some(completion) = self.completion.take() else {
            return;
        };
        let item = &completion.items[completion.selected];
        let range = completion.from..self.main().head;
        let Some((_, text, stops)) = item.snippet.map(|at| SNIPPETS[at]) else {
            self.edit(vec![Edit::insert(range, item.label.as_str())], None, out);
            return;
        };
        let line = self.buffer.line(self.buffer.line_of(range.start));
        let indent = &line[..line.len() - line.trim_start().len()];
        let newline = format!("{}{indent}", self.buffer.newline());
        let extra = newline.len() - 1;
        let place = |stop: usize| {
            range.start + stop + extra * text[..stop].bytes().filter(|b| *b == b'\n').count()
        };
        let mut groups = stops
            .iter()
            .map(|group| group.iter().map(|stop| place(*stop)).collect::<Vec<_>>());
        let first = groups.next().unwrap_or_default();
        let rest: Vec<Vec<usize>> = groups.collect();
        let text = text.replace('\n', &newline);
        self.edit(vec![Edit::insert(range, text)], None, out);
        self.stops = rest;
        self.place_stop(first);
    }

    fn place_stop(&mut self, stop: Vec<usize>) {
        if !stop.is_empty() {
            self.carets = stop.into_iter().rev().map(Caret::at).collect();
            self.settle();
            self.reveal = Some(Reveal::Nearest);
        }
    }

    fn enter(&mut self, out: &mut Vec<Action>) {
        self.edit_each(None, out, |buffer, caret| {
            let range = caret.range();
            let line = buffer.line_of(range.start);
            let current = buffer.line_range(line);
            let rest = buffer.text()[range.end..].split('\n').next().unwrap_or("");
            // Text before the caret decides the depth, so split the line at the caret first.
            let head = Buffer::new(buffer.text()[current.start..range.start].to_owned());
            let width = if head.line(0).trim().is_empty() {
                head.line(0).len()
            } else {
                indent_after(&head, 0, rest)
            };
            Edit::insert(range, format!("{}{}", buffer.newline(), " ".repeat(width)))
        });
    }

    fn delete(
        &mut self,
        typed: Option<f64>,
        out: &mut Vec<Action>,
        to: impl Fn(&Buffer, usize) -> usize,
    ) {
        self.edit_each(typed, out, |buffer, caret| {
            let range = if caret.is_empty() {
                let other = to(buffer, caret.head);
                caret.head.min(other)..caret.head.max(other)
            } else {
                caret.range()
            };
            Edit::insert(range, "")
        });
    }

    fn selected_text(&self) -> String {
        let mut carets = self.carets.clone();
        carets.sort_unstable_by_key(|caret| caret.range().start);
        let parts: Vec<&str> = carets
            .iter()
            .filter(|caret| !caret.is_empty())
            .map(|caret| &self.buffer.text()[caret.range()])
            .collect();
        if parts.is_empty() {
            let line = self.buffer.line(self.buffer.line_of(self.main().head));
            return format!("{line}\n");
        }
        parts.join("\n")
    }

    fn delete_lines(&mut self, out: &mut Vec<Action>) {
        let edits = self
            .selected_lines()
            .chunk_by(|a, b| a + 1 == *b)
            .map(|lines| {
                let (first, last) = (lines[0], lines[lines.len() - 1]);
                let mut start = self.buffer.line_range(first).start;
                let end = if last + 1 < self.buffer.line_count() {
                    self.buffer.line_range(last + 1).start
                } else {
                    if first > 0 {
                        start = self.buffer.line_range(first - 1).end;
                    }
                    self.buffer.text().len()
                };
                (start..end, String::new())
            })
            .collect();
        self.edit_lines(edits, out);
    }

    fn toggle_fold(&mut self, line: usize) {
        self.structure();
        let Some(fold) = self.structure.fold_at(line) else {
            return;
        };
        let start = self.buffer.line_range(line).start;
        if let Some(at) = self.closed.iter().position(|closed| *closed == start) {
            self.closed.swap_remove(at);
            return;
        }
        for caret in &mut self.carets {
            let at = self.buffer.line_of(caret.head);
            if fold.first < at && at < fold.last {
                *caret = Caret::at(self.buffer.line_range(line).end);
            }
        }
        self.closed.push(start);
        self.settle();
    }

    fn key(&mut self, key: Key, modifiers: Modifiers, now: f64, out: &mut Vec<Action>) {
        let Modifiers {
            alt,
            ctrl,
            shift,
            command,
            mac_cmd,
        } = modifiers;
        let emacs = ctrl && !mac_cmd && cfg!(target_os = "macos");
        if self.completion.is_some() && !command && !alt && !ctrl {
            match key {
                Key::ArrowDown | Key::ArrowUp => {
                    if let Some(completion) = &mut self.completion {
                        let count = completion.items.len();
                        let step = if key == Key::ArrowDown { 1 } else { count - 1 };
                        completion.selected = (completion.selected + step) % count;
                    }
                    return;
                }
                Key::Enter | Key::Tab => return self.accept_completion(out),
                Key::Escape => {
                    self.completion = None;
                    return;
                }
                _ => {}
            }
        }
        match key {
            Key::S if command => out.push(Action::Save),
            Key::Z if command => {
                self.typed_at = None;
                self.completion = None;
                out.push(if shift { Action::Redo } else { Action::Undo });
            }
            Key::Y if command => {
                self.typed_at = None;
                out.push(Action::Redo);
            }
            Key::F if command => self.open_find(),
            Key::G if command => self.step_match(!shift),
            Key::A if command => {
                self.carets = vec![Caret::span(0, self.buffer.text().len())];
                self.settle();
                self.completion = None;
            }
            Key::D if command => self.select_occurrence(false),
            Key::L if command && shift => self.select_occurrence(true),
            Key::L if command || emacs => {
                let lines = self.selected_lines();
                let start = self.buffer.line_range(lines[0]).start;
                let last = lines[lines.len() - 1] + 1;
                let end = if last < self.buffer.line_count() {
                    self.buffer.line_range(last).start
                } else {
                    self.buffer.text().len()
                };
                self.carets = vec![Caret::span(start, end)];
                self.moved(Reveal::Nearest);
            }
            Key::K if command && shift => self.delete_lines(out),
            Key::Slash if command => self.toggle_comment(out),
            Key::OpenBracket | Key::CloseBracket if command && alt => {
                let line = self.buffer.line_of(self.main().head);
                let start = self.buffer.line_range(line).start;
                if self.closed.contains(&start) != (key == Key::OpenBracket) {
                    self.toggle_fold(line);
                }
            }
            Key::OpenBracket if command => self.indent(false, out),
            Key::CloseBracket if command => self.indent(true, out),
            Key::Space if ctrl => self.suggest(true),
            Key::ArrowUp | Key::ArrowDown if command && alt => {
                self.add_caret(key == Key::ArrowDown);
            }
            Key::ArrowUp | Key::ArrowDown if alt => {
                self.shift_lines(key == Key::ArrowDown, shift, out);
            }
            Key::ArrowUp if command => self.move_carets(shift, |_, _| (0, None)),
            Key::ArrowDown if command => {
                self.move_carets(shift, |buffer, _| (buffer.text().len(), None));
            }
            Key::ArrowUp => self.move_rows(shift, -1),
            Key::ArrowDown => self.move_rows(shift, 1),
            Key::P if emacs => self.move_rows(shift, -1),
            Key::N if emacs => self.move_rows(shift, 1),
            Key::PageUp => self.move_rows(shift, -(self.page_rows as isize)),
            Key::PageDown => self.move_rows(shift, self.page_rows as isize),
            Key::Home | Key::ArrowLeft if key == Key::Home || command => {
                self.move_carets(shift, |buffer, caret| {
                    // First to the text, then to the margin.
                    let range = buffer.line_range(buffer.line_of(caret.head));
                    let line = &buffer.text()[range.clone()];
                    let text = range.start + line.len() - line.trim_start().len();
                    (
                        if caret.head == text {
                            range.start
                        } else {
                            text
                        },
                        None,
                    )
                });
            }
            Key::End | Key::ArrowRight if key == Key::End || command => {
                self.move_carets(shift, |buffer, caret| {
                    (buffer.line_range(buffer.line_of(caret.head)).end, None)
                });
            }
            Key::A if emacs => self.move_carets(shift, |buffer, caret| {
                (buffer.line_range(buffer.line_of(caret.head)).start, None)
            }),
            Key::E if emacs => self.move_carets(shift, |buffer, caret| {
                (buffer.line_range(buffer.line_of(caret.head)).end, None)
            }),
            Key::ArrowLeft if alt => self.move_carets(shift, |buffer, caret| {
                (previous_word(buffer.text(), caret.head), None)
            }),
            Key::ArrowRight if alt => self.move_carets(shift, |buffer, caret| {
                (next_word(buffer.text(), caret.head), None)
            }),
            Key::ArrowLeft => self.move_carets(shift, |buffer, caret| {
                if !shift && !caret.is_empty() {
                    return (caret.range().start, None);
                }
                (previous_grapheme(buffer.text(), caret.head), None)
            }),
            Key::ArrowRight => self.move_carets(shift, |buffer, caret| {
                if !shift && !caret.is_empty() {
                    return (caret.range().end, None);
                }
                (next_grapheme(buffer.text(), caret.head), None)
            }),
            Key::B if emacs => self.move_carets(shift, |buffer, caret| {
                (previous_grapheme(buffer.text(), caret.head), None)
            }),
            Key::F if emacs => self.move_carets(shift, |buffer, caret| {
                (next_grapheme(buffer.text(), caret.head), None)
            }),
            Key::Backspace if command => self.delete(None, out, |buffer, head| {
                let start = buffer.line_range(buffer.line_of(head)).start;
                if start == head {
                    previous_grapheme(buffer.text(), head)
                } else {
                    start
                }
            }),
            Key::Backspace if alt => {
                self.delete(None, out, |buffer, head| previous_word(buffer.text(), head))
            }
            Key::Backspace => {
                self.delete(Some(now), out, |buffer, head| {
                    previous_grapheme(buffer.text(), head)
                });
                if self.completion.is_some() {
                    self.suggest(false);
                }
            }
            Key::H if emacs => self.delete(Some(now), out, |buffer, head| {
                previous_grapheme(buffer.text(), head)
            }),
            Key::Delete if alt => {
                self.delete(None, out, |buffer, head| next_word(buffer.text(), head));
            }
            Key::Delete => self.delete(Some(now), out, |buffer, head| {
                next_grapheme(buffer.text(), head)
            }),
            Key::D if emacs => self.delete(Some(now), out, |buffer, head| {
                next_grapheme(buffer.text(), head)
            }),
            Key::K if emacs => self.delete(None, out, |buffer, head| {
                let end = buffer.line_range(buffer.line_of(head)).end;
                if end == head {
                    next_grapheme(buffer.text(), head)
                } else {
                    end
                }
            }),
            Key::Enter if command => {
                self.move_carets(false, |buffer, caret| {
                    (buffer.line_range(buffer.line_of(caret.head)).end, None)
                });
                self.enter(out);
            }
            Key::Enter => self.enter(out),
            Key::Tab if !self.stops.is_empty() => {
                let stop = self.stops.remove(0);
                self.place_stop(stop);
            }
            Key::Escape => {
                self.stops.clear();
                if self.find.open {
                    self.find.open = false;
                } else {
                    let main = self.main();
                    self.carets = vec![if self.carets.len() > 1 {
                        main
                    } else {
                        Caret::at(main.head)
                    }];
                }
            }
            _ => {}
        }
    }

    fn open_find(&mut self) {
        let range = self.main().range();
        let selected = &self.buffer.text()[range];
        if !selected.is_empty() && !selected.contains('\n') {
            self.find.query = selected.to_owned();
        }
        self.find.open = true;
        self.find.focus = true;
    }

    fn refresh_matches(&mut self) {
        let find = &mut self.find;
        let key = (
            self.buffer.revision(),
            find.query.clone(),
            find.match_case,
            find.whole_word,
            find.regex,
        );
        if find.key.as_ref() == Some(&key) {
            return;
        }
        find.key = Some(key);
        find.matches.clear();
        find.error = None;
        if find.query.is_empty() {
            return;
        }
        match find.pattern() {
            Ok(pattern) => find.matches.extend(
                pattern
                    .find_iter(self.buffer.text())
                    .map(|found| found.range())
                    .filter(|range| !range.is_empty()),
            ),
            Err(error) => find.error = Some(error.to_string()),
        }
    }

    fn step_match(&mut self, forward: bool) {
        self.refresh_matches();
        let matches = &self.find.matches;
        let range = self.main().range();
        let found = if forward {
            let at = matches.partition_point(|found| found.start < range.end);
            matches.get(at).or(matches.first())
        } else {
            let at = matches.partition_point(|found| found.start < range.start);
            at.checked_sub(1)
                .and_then(|at| matches.get(at))
                .or(matches.last())
        };
        if let Some(found) = found.cloned() {
            self.carets = vec![Caret::span(found.start, found.end)];
            self.moved(Reveal::Center);
        }
    }

    fn replace_matches(&mut self, all: bool, out: &mut Vec<Action>) {
        self.refresh_matches();
        let Ok(pattern) = self.find.pattern() else {
            return;
        };
        let current = self.main().range();
        if !all && !self.find.matches.contains(&current) {
            self.step_match(true);
            return;
        }
        let text = self.buffer.text();
        let edits: Vec<Edit> = pattern
            .captures_iter(text)
            .filter_map(|captures| {
                let range = captures.get(0)?.range();
                if range.is_empty() || (!all && range != current) {
                    return None;
                }
                let mut replacement = String::new();
                if self.find.regex {
                    captures.expand(&self.find.replacement, &mut replacement);
                } else {
                    replacement.push_str(&self.find.replacement);
                }
                Some(Edit::insert(range, replacement))
            })
            .collect();
        self.edit(edits, None, out);
        let main = self.main();
        self.carets = vec![main];
        if !all {
            self.step_match(true);
        }
    }

    fn find_bar(&mut self, ui: &mut Ui, palette: &Palette, out: &mut Vec<Action>) {
        if !self.find.open {
            return;
        }
        self.refresh_matches();
        let (mut forward, mut backward, mut replace, mut replace_all) = Default::default();
        egui::Frame::new()
            .fill(palette.chrome)
            .inner_margin(egui::Margin::symmetric(9, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let label = ui.label("Find");
                    let field = ui
                        .add(egui::TextEdit::singleline(&mut self.find.query).desired_width(150.0))
                        .labelled_by(label.id);
                    if std::mem::take(&mut self.find.focus) {
                        field.request_focus();
                    }
                    if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        forward = !ui.input(|i| i.modifiers.shift);
                        backward = !forward;
                        field.request_focus();
                    }
                    backward |= ui.button("Previous").clicked();
                    forward |= ui.button("Next").clicked();
                    ui.checkbox(&mut self.find.match_case, "Match case");
                    ui.checkbox(&mut self.find.whole_word, "Whole word");
                    ui.checkbox(&mut self.find.regex, "Regular expression");
                    let count = self.find.matches.len();
                    let current = self.main().range();
                    let status = match (&self.find.error, count) {
                        (Some(_), _) => "The expression is not valid".to_owned(),
                        (None, 0) if self.find.query.is_empty() => String::new(),
                        (None, 0) => "No matches".to_owned(),
                        _ => match self
                            .find
                            .matches
                            .binary_search_by_key(&current.start, |m| m.start)
                        {
                            Ok(at) => format!("{} of {count}", at + 1),
                            Err(_) => format!("{count} matches"),
                        },
                    };
                    ui.label(egui::RichText::new(status).color(palette.secondary));
                    if ui.button("Close").clicked() {
                        self.find.open = false;
                        self.take_focus = true;
                    }
                });
                if !self.read_only {
                    ui.horizontal_wrapped(|ui| {
                        let label = ui.label("Replace");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.find.replacement)
                                .desired_width(150.0),
                        )
                        .labelled_by(label.id);
                        replace = ui.button("Replace").clicked();
                        replace_all = ui.button("Replace all").clicked();
                    });
                }
                if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                    self.find.open = false;
                    self.take_focus = true;
                }
            });
        if forward || backward {
            self.step_match(forward);
        }
        if replace || replace_all {
            self.replace_matches(replace_all, out);
        }
    }

    fn events(&mut self, ui: &Ui, id: Id, out: &mut Vec<Action>) {
        let filter = egui::EventFilter {
            tab: self.completion.is_some() || !self.stops.is_empty(),
            horizontal_arrows: true,
            vertical_arrows: true,
            escape: true,
        };
        ui.memory_mut(|memory| memory.set_focus_lock_filter(id, filter));
        let owns_ime = ui.memory(|memory| memory.owns_ime_events(id));
        if !owns_ime {
            self.preedit.clear();
        }
        let (events, now) = ui.input(|i| (i.filtered_events(&filter), i.time));
        for event in events {
            match event {
                Event::Copy => ui.copy_text(self.selected_text()),
                Event::Cut => {
                    ui.copy_text(self.selected_text());
                    if self.carets.iter().all(|caret| caret.is_empty()) {
                        self.delete_lines(out);
                    } else {
                        self.delete(None, out, |_, head| head);
                    }
                }
                Event::Paste(text) => self.insert(&text, None, out),
                Event::Text(text) if self.preedit.is_empty() && text != "\n" && text != "\r" => {
                    self.insert(&text, Some(now), out);
                }
                Event::Ime(ImeEvent::Preedit { text, .. }) if owns_ime => {
                    if text != "\n" && text != "\r" {
                        self.preedit = text;
                        self.completion = None;
                        self.reveal = Some(Reveal::Nearest);
                    }
                }
                Event::Ime(ImeEvent::Commit(text)) if owns_ime => {
                    self.preedit.clear();
                    if !text.is_empty() && text != "\n" && text != "\r" {
                        self.insert(&text, Some(now), out);
                    }
                }
                // Keys belong to the input method while it is composing.
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } if self.preedit.is_empty() => self.key(key, modifiers, now, out),
                _ => {}
            }
        }
    }

    pub fn show(&mut self, ui: &mut Ui, palette: &Palette) -> Vec<Action> {
        let mut out = Vec::new();
        self.find_bar(ui, palette, &mut out);
        let id = Id::unique("latex-source");
        if std::mem::take(&mut self.take_focus) {
            ui.memory_mut(|memory| memory.request_focus(id));
        }
        let focused = ui.memory(|memory| memory.has_focus(id));
        if focused {
            self.events(ui, id, &mut out);
        }

        let font = FontId::monospace(13.0);
        let (row_height, advance) = ui.fonts_mut(|f| {
            (
                (f.row_height(&font) * 1.35).ceil(),
                f.glyph_width(&font, '0'),
            )
        });
        let folds = self.closed_folds();
        // Closed folds inside another closed fold are already hidden.
        let mut hidden: Vec<Range<usize>> = Vec::new();
        for fold in &folds {
            if hidden.last().is_none_or(|last| last.end <= fold.first) {
                hidden.push(fold.first + 1..fold.last);
            }
        }
        let skipped: usize = hidden.iter().map(ExactSizeIterator::len).sum();
        let rows = self.buffer.line_count() - skipped;
        let line_of_row = |row: usize| {
            hidden.iter().fold(row, |line, range| {
                if line >= range.start {
                    line + range.len()
                } else {
                    line
                }
            })
        };
        let row_of_line = |line: usize| {
            line - hidden
                .iter()
                .filter(|range| range.start <= line)
                .map(|range| (range.end.min(line + 1)) - range.start)
                .sum::<usize>()
        };
        let digits = self.buffer.line_count().ilog10() as f32 + 1.0;
        let gutter = (digits.max(3.0) * advance + 30.0).ceil();

        egui::ScrollArea::both()
            .id_salt("latex-source-scroll")
            .auto_shrink(false)
            .show_viewport(ui, |ui, viewport| {
                // Leaves room to scroll the last line up, and grows as longer lines appear.
                let height = rows as f32 * row_height + viewport.height() * 0.5;
                let width = (gutter + self.content_width + 40.0).max(viewport.width());
                ui.set_min_size(vec2(width, height));
                let origin = ui.min_rect().min;
                let visible = Rect::from_min_size(origin + viewport.min.to_vec2(), viewport.size());
                let text_left = origin.x + gutter;
                self.page_rows = ((viewport.height() / row_height) as usize)
                    .saturating_sub(1)
                    .max(1);

                let first_row = (viewport.top() / row_height).floor().max(0.0) as usize;
                let last_row = ((viewport.bottom() / row_height).ceil() as usize).min(rows);
                let lines: Vec<(usize, f32)> = (first_row..last_row)
                    .map(|row| (line_of_row(row), origin.y + row as f32 * row_height))
                    .collect();

                let response = ui.interact(visible, id, Sense::click_and_drag());
                let layout = |ui: &Ui, line: usize| -> Arc<Galley> {
                    let text = self.buffer.line(line);
                    let mut job = LayoutJob::default();
                    job.wrap.max_width = f32::INFINITY;
                    for (range, style) in highlight(text) {
                        let mut format = TextFormat::simple(font.clone(), palette.style(style));
                        format.italics = style == Style::Comment;
                        job.append(&text[range], 0.0, format);
                    }
                    ui.fonts_mut(|f| f.layout_job(job))
                };
                let x_of = |galley: &Galley, line: usize, offset: usize| {
                    let start = self.buffer.line_range(line).start;
                    let end = offset - start;
                    let column = self.buffer.line(line)[..end].chars().count();
                    text_left + galley.pos_from_cursor(CCursor::new(column)).min.x
                };
                let galleys: Vec<Arc<Galley>> =
                    lines.iter().map(|(line, _)| layout(ui, *line)).collect();
                let widest = galleys.iter().fold(0.0f32, |w, g| w.max(g.size().x));

                // Text first, so selections and matches can be painted below it.
                let painter = ui
                    .painter()
                    .with_clip_rect(visible.intersect(ui.clip_rect()));
                painter.rect_filled(visible, 0.0, palette.surface);
                let main = self.main();
                let main_line = self.buffer.line_of(main.head);
                let (mut blocks, mut caret_rects) = (Vec::new(), Vec::new());
                let needle = Some(main.range())
                    .filter(|range| (2..200).contains(&range.len()))
                    .map(|range| &self.buffer.text()[range])
                    .filter(|text| !text.trim().is_empty() && !text.contains('\n'));
                for ((line, y), galley) in lines.iter().zip(&galleys) {
                    let range = self.buffer.line_range(*line);
                    let row = |from: f32, to: f32| {
                        Rect::from_min_max(pos2(from, *y), pos2(to, *y + row_height))
                    };
                    if *line == main_line && focused {
                        painter.rect_filled(
                            row(visible.left(), visible.right()),
                            0.0,
                            palette.active_line,
                        );
                    }
                    if let Some(needle) = needle {
                        for (at, _) in self.buffer.line(*line).match_indices(needle) {
                            let from = x_of(galley, *line, range.start + at);
                            let to = x_of(galley, *line, range.start + at + needle.len());
                            blocks.push((row(from, to), palette.hover));
                        }
                    }
                    if self.find.open {
                        let at = self.find.matches.partition_point(|m| m.end <= range.start);
                        for found in self.find.matches[at..]
                            .iter()
                            .take_while(|m| m.start < range.end)
                        {
                            let from = x_of(galley, *line, found.start.max(range.start));
                            let to = x_of(galley, *line, found.end.min(range.end));
                            blocks.push((row(from, to), palette.found));
                        }
                    }
                    for caret in &self.carets {
                        let selected = caret.range();
                        if !selected.is_empty()
                            && selected.start <= range.end
                            && selected.end >= range.start
                        {
                            let from = x_of(galley, *line, selected.start.max(range.start));
                            let mut to = x_of(galley, *line, selected.end.min(range.end));
                            if selected.end > range.end {
                                to += advance;
                            }
                            blocks.push((row(from, to), palette.selection));
                        }
                        if range.start <= caret.head && caret.head <= range.end {
                            let x = x_of(galley, *line, caret.head);
                            caret_rects.push((row(x, x + 1.5), *caret == main));
                        }
                    }
                }
                for (rect, color) in blocks {
                    painter.rect_filled(rect, 0.0, color);
                }

                let mut marks: Vec<Range<usize>> = Vec::new();
                if focused && self.carets.len() == 1 {
                    if let Some((a, b)) = matching_bracket(self.buffer.text(), main.head) {
                        marks.extend([a..a + 1, b..b + 1]);
                    }
                    if self.structure_revision == Some(self.buffer.revision()) {
                        let inside =
                            |span: &Range<usize>| span.start <= main.head && main.head <= span.end;
                        if let Some((begin, end)) = self
                            .structure
                            .environments
                            .iter()
                            .find(|(begin, end)| inside(begin) || inside(end))
                        {
                            marks.extend([begin.clone(), end.clone()]);
                        }
                    }
                }
                for ((line, y), galley) in lines.iter().zip(&galleys) {
                    let range = self.buffer.line_range(*line);
                    for mark in &marks {
                        if range.start <= mark.start && mark.end <= range.end {
                            let from = x_of(galley, *line, mark.start);
                            let to = x_of(galley, *line, mark.end);
                            painter.hline(
                                from..=to,
                                *y + row_height - 2.0,
                                egui::Stroke::new(1.5, palette.accent),
                            );
                        }
                    }
                    let top = *y + (row_height - galley.size().y) / 2.0;
                    painter.galley(pos2(text_left, top), Arc::clone(galley), palette.text);
                    if folds.iter().any(|fold| fold.first == *line) {
                        painter.text(
                            pos2(text_left + galley.size().x + 6.0, *y + row_height / 2.0),
                            egui::Align2::LEFT_CENTER,
                            "…",
                            font.clone(),
                            palette.secondary,
                        );
                    }
                }

                // The gutter stays in place while text scrolls sideways below it.
                let gutter_rect =
                    Rect::from_min_size(visible.min, vec2(gutter - 6.0, visible.height()));
                painter.rect_filled(gutter_rect, 0.0, palette.chrome);
                for (line, y) in &lines {
                    let middle = *y + row_height / 2.0;
                    painter.text(
                        pos2(gutter_rect.right() - 18.0, middle),
                        egui::Align2::RIGHT_CENTER,
                        line + 1,
                        FontId::monospace(12.0),
                        if *line == main_line {
                            palette.text
                        } else {
                            palette.secondary
                        },
                    );
                    if self.structure.fold_at(*line).is_some() {
                        let closed = folds.iter().any(|fold| fold.first == *line);
                        painter.text(
                            pos2(gutter_rect.right() - 8.0, middle),
                            egui::Align2::CENTER_CENTER,
                            if closed { "›" } else { "⌄" },
                            FontId::monospace(12.0),
                            palette.secondary,
                        );
                    }
                }

                let main_rect = caret_rects.iter().find(|(_, main)| *main).map(|(r, _)| *r);
                if focused {
                    for (rect, _) in &caret_rects {
                        if rect.left() >= gutter_rect.right() {
                            painter.rect_filled(*rect, 0.0, palette.accent);
                        }
                    }
                    if let Some(rect) = main_rect {
                        if !self.preedit.is_empty() {
                            let galley = painter.layout_no_wrap(
                                self.preedit.clone(),
                                font.clone(),
                                palette.text,
                            );
                            let area =
                                Rect::from_min_size(rect.min, vec2(galley.size().x, row_height));
                            painter.rect_filled(area, 0.0, palette.surface);
                            painter.hline(
                                area.x_range(),
                                area.bottom() - 2.0,
                                egui::Stroke::new(1.0, palette.text),
                            );
                            painter.galley(rect.min, galley, palette.text);
                        }
                        if !self.read_only {
                            ui.output_mut(|output| {
                                output.ime = Some(egui::output::IMEOutput {
                                    purpose: egui::IMEPurpose::Normal,
                                    rect: visible,
                                    cursor_rect: rect,
                                    should_interrupt_composition: false,
                                });
                            });
                        }
                    }
                }

                // Pointer positions map to a row by height and to a byte by the row's layout.
                let hit = |ui: &Ui, position: Pos2| -> usize {
                    let row = ((position.y - origin.y) / row_height).floor().max(0.0) as usize;
                    let line = line_of_row(row.min(rows - 1));
                    let galley = layout(ui, line);
                    let cursor = galley.cursor_from_pos(vec2(position.x - text_left, 1.0));
                    let text = self.buffer.line(line);
                    self.buffer.line_range(line).start + byte_at_column(text, cursor.index.0)
                };
                let pointer = response
                    .interact_pointer_pos()
                    .map(|position| (position, hit(ui, position)));
                let in_gutter = |position: Pos2| position.x < gutter_rect.right();
                if response.hovered() {
                    let over = ui.input(|i| i.pointer.hover_pos());
                    ui.set_cursor_icon(if over.is_some_and(in_gutter) {
                        egui::CursorIcon::PointingHand
                    } else {
                        egui::CursorIcon::Text
                    });
                }

                // The caret may be on a line outside the viewport, so lay it out on demand.
                if let Some(reveal) = self.reveal.take() {
                    let galley = layout(ui, main_line);
                    let x = x_of(&galley, main_line, main.head);
                    let y = origin.y + row_of_line(main_line) as f32 * row_height;
                    let rect = Rect::from_min_max(
                        pos2(x - gutter - 24.0, y),
                        pos2(x + 24.0, y + row_height),
                    );
                    ui.scroll_to_rect_animation(
                        rect,
                        (reveal == Reveal::Center).then_some(Align::Center),
                        egui::style::ScrollAnimation::none(),
                    );
                    ui.ctx().request_repaint();
                }
                self.content_width = self.content_width.max(widest);
                let asked = self.accessibility(
                    ui,
                    id,
                    &lines,
                    &font,
                    vec2(text_left, origin.y),
                    row_height,
                );
                if let Some(caret) = asked {
                    self.carets = vec![caret];
                    self.moved(Reveal::Nearest);
                    ui.ctx().request_repaint();
                }
                if let Some((position, offset)) = pointer {
                    if in_gutter(position) && self.drag_anchor.is_none() {
                        if response.clicked() {
                            self.toggle_fold(self.buffer.line_of(offset));
                        }
                    } else {
                        self.pointer(ui, &response, offset);
                    }
                }
                if response.drag_stopped() || response.clicked() {
                    self.drag_anchor = None;
                }
                if let Some(rect) = main_rect.filter(|_| focused) {
                    self.completion_popup(ui, rect, palette, &mut out);
                }
            });
        // Folding markers and environment marks come from a parse of the current text.
        self.structure();
        out
    }

    fn pointer(&mut self, ui: &Ui, response: &egui::Response, offset: usize) {
        let (modifiers, pressed) = ui.input(|i| (i.modifiers, i.pointer.any_pressed()));
        if pressed {
            ui.memory_mut(|memory| {
                memory.request_focus(response.id);
                memory.interrupt_ime();
            });
            self.preedit.clear();
            self.stops.clear();
        }
        if response.triple_clicked() {
            let line = self.buffer.line_of(offset);
            let range = self.buffer.line_range(line);
            self.carets = vec![Caret::span(range.start, range.end)];
        } else if response.double_clicked() {
            let word = word_at(self.buffer.text(), offset);
            self.carets = vec![Caret::span(word.start, word.end)];
        } else if pressed && !response.clicked() {
            self.drag_anchor = Some(offset);
            if modifiers.shift {
                let anchor = self.main().anchor;
                self.drag_anchor = Some(anchor);
                self.carets = vec![Caret::span(anchor, offset)];
            } else if modifiers.command {
                self.carets.push(Caret::at(offset));
            } else {
                self.carets = vec![Caret::at(offset)];
            }
        } else if let Some(anchor) = self.drag_anchor.filter(|_| response.dragged()) {
            if modifiers.alt {
                self.select_rectangle(anchor, offset);
            } else if let Some(main) = self.carets.last_mut() {
                *main = Caret::span(anchor, offset);
            }
            self.reveal = Some(Reveal::Nearest);
        } else {
            return;
        }
        let reveal = self.reveal;
        self.moved(Reveal::Nearest);
        self.reveal = reveal;
    }

    fn select_rectangle(&mut self, anchor: usize, head: usize) {
        let column = |offset: usize| {
            let line = self.buffer.line_of(offset);
            let start = self.buffer.line_range(line).start;
            (line, self.buffer.text()[start..offset].chars().count())
        };
        let ((from_line, from), (to_line, to)) = (column(anchor), column(head));
        self.carets = (from_line.min(to_line)..=from_line.max(to_line))
            .map(|line| {
                let start = self.buffer.line_range(line).start;
                let text = self.buffer.line(line);
                Caret::span(
                    start + byte_at_column(text, from),
                    start + byte_at_column(text, to),
                )
            })
            .collect();
    }

    fn completion_popup(&mut self, ui: &Ui, caret: Rect, palette: &Palette, out: &mut Vec<Action>) {
        let Some(completion) = &mut self.completion else {
            return;
        };
        let mut chosen = None;
        egui::Area::new(Id::unique("latex-completion"))
            .order(egui::Order::Foreground)
            .fixed_pos(caret.left_bottom() + vec2(-4.0, 2.0))
            .constrain(true)
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_width(280.0);
                    egui::ScrollArea::vertical()
                        .max_height(220.0)
                        .show(ui, |ui| {
                            for (at, item) in completion.items.iter().enumerate() {
                                let selected = at == completion.selected;
                                let row = ui.add(
                                    egui::Button::selectable(
                                        selected,
                                        egui::RichText::new(&item.label).monospace(),
                                    )
                                    .right_text(
                                        egui::RichText::new(item.detail).color(palette.secondary),
                                    )
                                    .min_size(vec2(270.0, 0.0)),
                                );
                                if selected {
                                    row.scroll_to_me(None);
                                }
                                if row.clicked() {
                                    chosen = Some(at);
                                }
                            }
                        });
                });
            });
        if let Some(at) = chosen {
            completion.selected = at;
            self.accept_completion(out);
            self.take_focus = true;
        }
    }

    /// Exposes the text and returns the selection a screen reader asked for.
    fn accessibility(
        &self,
        ui: &Ui,
        id: Id,
        visible: &[(usize, f32)],
        font: &FontId,
        origin: Vec2,
        row_height: f32,
    ) -> Option<Caret> {
        let label = if self.read_only {
            "LaTeX source, read only"
        } else {
            "LaTeX source"
        };
        let active = ui.ctx().accesskit_node_builder(id, |node| {
            node.set_role(egui::accesskit::Role::MultilineTextInput);
            node.set_label(label);
            node.set_description(
                "Command S saves, Command Z undoes, Command Shift Z redoes, Command F finds.",
            );
            if self.read_only {
                node.set_read_only();
            }
        });
        active?;
        let count = self.buffer.line_count();
        let main = self.main();
        // shortcut: a long document is announced one page at a time, because egui rebuilds every
        // announced line each frame. Expose all lines once egui caches those nodes (egui #9054).
        let lines = if count <= FULL_ACCESSIBLE_LINES {
            0..count
        } else {
            let caret = self.buffer.line_of(main.head);
            let first = visible.first().map_or(caret, |(line, _)| *line);
            let last = visible.last().map_or(caret, |(line, _)| *line);
            if (first..=last).contains(&caret) {
                first..last + 1
            } else {
                caret.saturating_sub(20)..(caret + 20).min(count)
            }
        };
        let start = self.buffer.line_range(lines.start).start;
        let end = self.buffer.line_range(lines.end - 1).end;
        let text = &self.buffer.text()[start..end];
        let mut job = LayoutJob::simple(
            text.to_owned(),
            font.clone(),
            egui::Color32::PLACEHOLDER,
            f32::INFINITY,
        );
        job.break_on_newline = true;
        let galley = ui.fonts_mut(|f| f.layout_job(job));
        let cursor = |offset: usize| {
            let offset = offset.clamp(start, end) - start;
            CCursor::new(text[..offset].chars().count())
        };
        let selection = CCursorRange::two(cursor(main.anchor), cursor(main.head));
        let top = origin + vec2(0.0, lines.start as f32 * row_height);
        // AccessKit gives a multi-line field no value of its own, and macOS then reports no text.
        ui.ctx()
            .accesskit_node_builder(id, |node| node.set_value(text));
        egui::text_selection::accesskit_text::update_accesskit_for_text_widget(
            ui.ctx(),
            id,
            Some(selection),
            egui::emath::TSTransform::from_translation(top),
            &galley,
        );
        let asked = asked_selection(ui, id, &galley, selection)?;
        let offset = |cursor: CCursor| start + byte_at_column(text, cursor.index.0);
        Some(Caret::span(offset(asked.secondary), offset(asked.primary)))
    }
}

/// The selection a screen reader asked for, in characters of the text it was given.
pub fn asked_selection(
    ui: &Ui,
    id: Id,
    galley: &Galley,
    selection: CCursorRange,
) -> Option<CCursorRange> {
    let (mut asked, mut found) = (selection, false);
    let os = ui.ctx().os();
    ui.input(|input| {
        for event in &input.events {
            if matches!(event, Event::AccessKitActionRequest(_)) {
                found |= asked.on_event(os, event, galley, id);
            }
        }
    });
    found.then_some(asked)
}

impl Find {
    fn pattern(&self) -> Result<Regex, regex::Error> {
        let mut pattern = if self.regex {
            self.query.clone()
        } else {
            regex::escape(&self.query)
        };
        if self.whole_word {
            pattern = format!(r"\b(?:{pattern})\b");
        }
        RegexBuilder::new(&pattern)
            .case_insensitive(!self.match_case)
            .multi_line(true)
            .build()
    }
}
