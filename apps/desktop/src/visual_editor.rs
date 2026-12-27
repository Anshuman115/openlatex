//! Visual editing surface. It shows and edits the same buffer as the Source editor.

use crate::{
    source_editor::{
        Action as EditorAction, SourceEditor, asked_selection, next_grapheme, next_word,
        previous_grapheme, previous_word, word_at,
    },
    theme::{Palette, document_font},
    visual_model::{Block, BlockKind, Cell, CellKind, Style, build, decoded_units, fixed_parts},
};
use eframe::egui::{
    self, Event, FontId, Galley, Id, ImeEvent, Key, Modifiers, Pos2, Rect, RichText, Sense, Ui,
    pos2,
    text::{CCursor, CCursorRange, LayoutJob, TextFormat},
    vec2,
};
use openlatex_document::{NodeKind, Projection, escape_literal, project};
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
    sync::Arc,
};

const TYPING_GROUP_SECONDS: f64 = 0.9;
const MARGIN: f32 = 24.0;
const INDENT: f32 = 26.0;
const MAX_WIDTH: f32 = 760.0;
const CELL_PADDING: f32 = 6.0;
const PROTECTED: &str = "This part is custom LaTeX. Select it and edit its exact source.";

pub enum Action {
    Editor(EditorAction),
    /// Show this source range in the Source editor.
    Source(Range<usize>),
    /// Open an included file.
    Include(String),
}

/// A caret position: block, then cell.
type Place = (usize, usize);

#[derive(PartialEq)]
enum Check {
    /// Typing: fields, protected source and structure must stay as they are.
    Text,
    /// Formatting adds or removes emphasis, and nothing else.
    Format,
    /// A field was replaced and has been checked by the parser.
    Field,
}

struct Field {
    source: Range<usize>,
    kind: Option<NodeKind>,
    node: Option<usize>,
    value: String,
    error: Option<String>,
}

struct Placed {
    rect: Rect,
    job: LayoutJob,
}

pub struct VisualEditor {
    projection: Option<(u64, Projection)>,
    blocks: Vec<Block>,
    anchor: Place,
    head: Place,
    /// Source offset of the caret; kept exact while typing at the edge of a formatted range.
    offset: Option<usize>,
    /// Source offset to place the caret at once the text has been read again.
    pending: Option<usize>,
    goal: Option<f32>,
    layout: Vec<Placed>,
    layout_key: Option<(u64, u32, bool)>,
    heights: HashMap<u64, f32>,
    /// Counts rebuilds of `blocks`.
    version: u64,
    field: Option<Field>,
    issue: Option<String>,
    preedit: String,
    reveal: bool,
    group_prefix: String,
    group: u64,
    typed_at: Option<f64>,
}

impl Default for VisualEditor {
    fn default() -> Self {
        let mut random = [0u8; 8];
        // The prefix only separates undo groups of different editors, so a fallback is harmless.
        let _ = getrandom::fill(&mut random);
        Self {
            projection: None,
            blocks: Vec::new(),
            anchor: (0, 0),
            head: (0, 0),
            offset: None,
            pending: None,
            goal: None,
            layout: Vec::new(),
            layout_key: None,
            heights: HashMap::new(),
            version: 0,
            field: None,
            issue: None,
            preedit: String::new(),
            reveal: false,
            group_prefix: format!("visual:{:016x}", u64::from_ne_bytes(random)),
            group: 0,
            typed_at: None,
        }
    }
}

impl VisualEditor {
    /// Moves the caret to a source offset and shows it.
    pub fn place(&mut self, source: usize) {
        self.pending = Some(source);
        self.reveal = true;
    }

    /// Reads the buffer again if it changed.
    fn refresh(&mut self, editor: &mut SourceEditor) {
        let revision = editor.revision();
        let known = self
            .projection
            .as_ref()
            .is_some_and(|(at, _)| *at == revision);
        if known && self.pending.is_none() {
            return;
        }
        if !known {
            let kept = self.pending.or(self.offset).or_else(|| {
                let block = self.blocks.get(self.head.0)?;
                Some(
                    block
                        .cells
                        .get(self.head.1)
                        .map_or(block.end(), |cell| cell.source.start),
                )
            });
            self.projection = Some((revision, project(editor.text(), 0)));
            self.pending = editor.take_changed_at().or(kept).or(Some(0));
            self.field = None;
        }
        let Some((_, projection)) = &self.projection else {
            return;
        };
        let source = editor.text();
        let mut at = self.pending.take().unwrap_or(0).min(source.len());
        while !source.is_char_boundary(at) {
            at -= 1;
        }
        self.blocks = build(source, projection, Some(at));
        self.version += 1;
        self.head = self.locate(at);
        self.anchor = self.head;
        self.offset = Some(at).filter(|at| self.touches(*at));
    }

    /// True if typing at `at` appears at the caret.
    fn touches(&self, at: usize) -> bool {
        let block = &self.blocks[self.head.0];
        let before = self
            .head
            .1
            .checked_sub(1)
            .map(|i| block.cells[i].source.end);
        let after = block.cells.get(self.head.1).map(|cell| cell.source.start);
        before == Some(at) || after == Some(at) || block.cells.is_empty() && block.home == at
    }

    fn locate(&self, at: usize) -> Place {
        let distance = |block: &Block| {
            if block.kind == BlockKind::Setup {
                usize::MAX
            } else if at < block.start() {
                block.start() - at
            } else {
                at.saturating_sub(block.end())
            }
        };
        let index = (0..self.blocks.len()).min_by_key(|index| distance(&self.blocks[*index]));
        let index = index.unwrap_or(0);
        let cells = &self.blocks[index].cells;
        (index, cells.partition_point(|cell| cell.source.start < at))
    }

    fn selection(&self) -> Option<(Place, Place)> {
        let (from, to) = (self.anchor.min(self.head), self.anchor.max(self.head));
        (from != to).then_some((from, to))
    }

    /// Selected cells of one block.
    fn selected_in(&self, block: usize) -> Range<usize> {
        let Some((from, to)) = self.selection() else {
            return 0..0;
        };
        if block < from.0 || block > to.0 {
            return 0..0;
        }
        let start = if block == from.0 { from.1 } else { 0 };
        let end = if block == to.0 {
            to.1
        } else {
            self.blocks[block].cells.len()
        };
        start..end
    }

    fn go(&mut self, place: Place, extend: bool) {
        self.head = place;
        if !extend {
            self.anchor = place;
        }
        self.offset = None;
        self.typed_at = None;
        self.goal = None;
        self.reveal = true;
        self.issue = None;
    }

    /// Source offset where typed text goes.
    fn insertion(&self) -> Option<usize> {
        if self.offset.is_some() {
            return self.offset;
        }
        let block = &self.blocks[self.head.0];
        if block.kind == BlockKind::Setup {
            return None;
        }
        let before = self.head.1.checked_sub(1).map(|i| &block.cells[i]);
        let after = block.cells.get(self.head.1);
        let typed = |cell: &Cell| matches!(cell.kind, CellKind::Text | CellKind::Space);
        match (before, after) {
            (Some(cell), _) if typed(cell) => Some(cell.source.end),
            (_, Some(cell)) if typed(cell) => Some(cell.source.start),
            (Some(cell), _) => Some(cell.source.end),
            (_, Some(cell)) => Some(cell.source.start),
            (None, None) => Some(block.home),
        }
    }

    /// The source behind the selection, protected parts included, or the caret's place in it.
    fn exact_source(&self) -> Range<usize> {
        let mut range: Option<Range<usize>> = None;
        if let Some((from, to)) = self.selection() {
            for index in from.0..=to.0 {
                for cell in &self.blocks[index].cells[self.selected_in(index)] {
                    let start = range
                        .as_ref()
                        .map_or(cell.source.start, |range| range.start);
                    range = Some(start..cell.source.end);
                }
            }
        }
        range.unwrap_or_else(|| {
            let at = self
                .insertion()
                .unwrap_or_else(|| self.blocks[self.head.0].start());
            at..at
        })
    }

    /// Source ranges of the selected text, or `None` if it includes protected source.
    fn selected_source(&self) -> Option<Vec<Range<usize>>> {
        let (from, to) = self.selection()?;
        let mut ranges: Vec<Range<usize>> = Vec::new();
        let mut previous: Option<&Block> = None;
        for index in from.0..=to.0 {
            let block = &self.blocks[index];
            let paragraph =
                |block: &Block| block.kind == BlockKind::Paragraph && block.marker.is_none();
            if let Some(previous) = previous.filter(|_| paragraph(block)) {
                // Paragraph breaks inside the selection go too, unless they hold other source.
                ranges.push(previous.end()..block.start());
            }
            for cell in &block.cells[self.selected_in(index)] {
                if cell.kind == CellKind::Atom {
                    return None;
                }
                match ranges.last_mut() {
                    Some(last) if last.end == cell.source.start => last.end = cell.source.end,
                    _ => ranges.push(cell.source.clone()),
                }
            }
            previous = Some(block);
        }
        ranges.retain(|range| !range.is_empty());
        Some(ranges)
    }

    /// Applies source edits if they change nothing but what the author sees being changed.
    fn apply(
        &mut self,
        editor: &mut SourceEditor,
        edits: Vec<(Range<usize>, String)>,
        caret: usize,
        typed: Option<f64>,
        check: Check,
        out: &mut Vec<Action>,
    ) -> bool {
        let Some((_, before)) = self.projection.as_ref().filter(|_| !editor.read_only) else {
            return false;
        };
        let source = editor.text();
        let mut candidate = String::with_capacity(source.len() + 64);
        let mut end = 0;
        for (range, text) in &edits {
            candidate.push_str(&source[end..range.start]);
            candidate.push_str(text);
            end = range.end;
        }
        candidate.push_str(&source[end..]);
        let after = project(&candidate, 0);
        let structure = check == Check::Text;
        if check != Check::Field
            && fixed_parts(source, before, structure) != fixed_parts(&candidate, &after, structure)
        {
            self.issue = Some(
                "That change would alter the LaTeX around it. Make it in the Source editor.".into(),
            );
            return false;
        }
        let continues = typed
            .zip(self.typed_at)
            .is_some_and(|(now, last)| now - last <= TYPING_GROUP_SECONDS);
        if !continues {
            self.group += 1;
        }
        let group = format!("{}:{}", self.group_prefix, self.group);
        let Some(action) = editor.apply_visual(&edits, group) else {
            return false;
        };
        out.push(Action::Editor(action));
        self.typed_at = typed;
        self.projection = Some((editor.revision(), after));
        self.pending = Some(caret);
        self.goal = None;
        self.issue = None;
        self.field = None;
        self.reveal = true;
        self.refresh(editor);
        true
    }

    fn insert(
        &mut self,
        editor: &mut SourceEditor,
        text: &str,
        typed: Option<f64>,
        out: &mut Vec<Action>,
    ) {
        let selected = self.selection();
        let place = selected.map_or(self.head, |(from, _)| from);
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let text = if self.blocks[place.0].kind == BlockKind::Paragraph {
            text.replace('\n', editor.newline())
        } else {
            text.replace('\n', " ")
        };
        let text = escape_literal(&text);
        let mut edits: Vec<(Range<usize>, String)> = if selected.is_some() {
            let Some(ranges) = self.selected_source() else {
                self.issue = Some(PROTECTED.into());
                return;
            };
            ranges
                .into_iter()
                .map(|range| (range, String::new()))
                .collect()
        } else {
            let Some(at) = self.insertion() else {
                self.issue = Some(PROTECTED.into());
                return;
            };
            vec![(at..at, String::new())]
        };
        let Some(first) = edits.first_mut() else {
            return;
        };
        let caret = first.0.start + text.len();
        first.1 = text;
        self.apply(editor, edits, caret, typed, Check::Text, out);
    }

    fn enter(&mut self, editor: &mut SourceEditor, out: &mut Vec<Action>) {
        if let Some(field) = self.atom_at_selection() {
            self.open_field(editor, field);
            return;
        }
        let block = &self.blocks[self.head.0];
        match block.kind {
            BlockKind::TableCell(table, ..) => {
                let next = self.head.0 + 1;
                let inside = |block: &Block| matches!(block.kind, BlockKind::TableCell(at, ..) if at == table);
                if self.blocks.get(next).is_some_and(inside) {
                    self.go((next, 0), false);
                } else {
                    self.issue =
                        Some("This is the last table cell. Add rows or columns in Source.".into());
                }
            }
            BlockKind::Paragraph | BlockKind::DisplayMath => {
                if self.selection().is_some() {
                    self.insert(editor, "", None, out);
                }
                let block = &self.blocks[self.head.0];
                let Some(at) = self.insertion() else { return };
                // Spaces around the break belong to neither paragraph.
                let (before, after) = block.cells.split_at(self.head.1);
                let before = before.iter().rev().take_while(|cell| cell.is_blank());
                let after = after.iter().take_while(|cell| cell.is_blank());
                let from = before.last().map_or(at, |cell| cell.source.start.min(at));
                let to = after.last().map_or(at, |cell| cell.source.end.max(at));
                let text = editor.newline().repeat(2);
                let caret = from + text.len();
                self.apply(
                    editor,
                    vec![(from..to, text)],
                    caret,
                    None,
                    Check::Text,
                    out,
                );
            }
            _ => self.issue = Some("Paragraph breaks are not possible here. Use Source.".into()),
        }
    }

    fn delete(
        &mut self,
        editor: &mut SourceEditor,
        forward: bool,
        word: bool,
        now: f64,
        out: &mut Vec<Action>,
    ) {
        if self.selection().is_some() {
            self.insert(editor, "", None, out);
            return;
        }
        let head = self.head;
        let target = self.step(head, forward, word);
        if target == head {
            return;
        }
        if target.0 == head.0 {
            let block = &self.blocks[head.0];
            let cells = &block.cells[head.1.min(target.1)..head.1.max(target.1)];
            if cells.iter().any(|cell| cell.kind == CellKind::Atom) {
                // The first press selects a field, so it is never removed unseen.
                self.anchor = target;
                self.offset = None;
                self.issue = Some(PROTECTED.into());
                return;
            }
            self.anchor = target;
            let ranges = self.selected_source().unwrap_or_default();
            self.anchor = head;
            let Some(first) = ranges.first() else { return };
            let caret = first.start;
            let edits = ranges
                .into_iter()
                .map(|range| (range, String::new()))
                .collect();
            self.apply(editor, edits, caret, Some(now), Check::Text, out);
            return;
        }
        // At a paragraph edge, joining removes only the blank lines between two paragraphs.
        let (upper, lower) = (head.0.min(target.0), head.0.max(target.0));
        let (first, second) = (&self.blocks[upper], &self.blocks[lower]);
        let between = first.end()..second.start();
        let joins = first.kind == BlockKind::Paragraph
            && second.kind == BlockKind::Paragraph
            && second.marker.is_none()
            && between.start < between.end
            && editor.text()[between.clone()].trim().is_empty();
        if joins {
            let caret = between.start;
            let edits = vec![(between, String::new())];
            self.apply(editor, edits, caret, None, Check::Text, out);
        } else {
            self.issue = Some("These parts cannot be joined here. Use Source.".into());
        }
    }

    /// The caret position one character or word away.
    fn step(&self, (index, cell): Place, forward: bool, word: bool) -> Place {
        let block = &self.blocks[index];
        if forward && cell == block.cells.len() {
            return if index + 1 < self.blocks.len() {
                (index + 1, 0)
            } else {
                (index, cell)
            };
        }
        if !forward && cell == 0 {
            return match index.checked_sub(1) {
                Some(index) => (index, self.blocks[index].cells.len()),
                None => (0, 0),
            };
        }
        let beside = if forward { cell } else { cell - 1 };
        if block.cells[beside].kind == CellKind::Atom {
            return (index, if forward { cell + 1 } else { cell - 1 });
        }
        let at = block.char_at(cell);
        let byte = block
            .text
            .char_indices()
            .nth(at)
            .map_or(block.text.len(), |(byte, _)| byte);
        let target = match (forward, word) {
            (true, false) => next_grapheme(&block.text, byte),
            (false, false) => previous_grapheme(&block.text, byte),
            (true, true) => next_word(&block.text, byte),
            (false, true) => previous_word(&block.text, byte),
        };
        let target = block.text[..target].chars().count();
        // Stop at a field instead of jumping over it.
        let mut to = cell;
        while (forward && block.char_at(to) < target || !forward && block.char_at(to) > target)
            && block.cells[if forward { to } else { to - 1 }].kind != CellKind::Atom
        {
            to = if forward { to + 1 } else { to - 1 };
        }
        (index, to)
    }

    fn atom_at_selection(&self) -> Option<Place> {
        let (from, to) = self.selection()?;
        let single = from.0 == to.0 && to.1 == from.1 + 1;
        (single && self.blocks[from.0].cells[from.1].kind == CellKind::Atom).then_some(from)
    }

    fn open_field(&mut self, editor: &SourceEditor, (block, cell): Place) {
        let cell = &self.blocks[block].cells[cell];
        let nodes = self
            .projection
            .iter()
            .flat_map(|(_, projection)| &projection.nodes);
        let node = nodes.into_iter().find(|node| Some(node.id) == cell.node);
        let editable = node.filter(|node| node.kind != NodeKind::Protected);
        self.field = Some(Field {
            source: cell.source.clone(),
            kind: node.map(|node| node.kind),
            node: editable.map(|node| node.id),
            value: editable
                .and_then(|node| node.text.clone())
                .unwrap_or_else(|| editor.text()[cell.source.clone()].to_owned()),
            error: None,
        });
    }

    fn format(&mut self, editor: &mut SourceEditor, kind: NodeKind, out: &mut Vec<Action>) {
        let Some((from, to)) = self.selection() else {
            self.issue = Some("Select text before applying formatting.".into());
            return;
        };
        let Some((_, projection)) = &self.projection else {
            return;
        };
        let source = editor.text();
        let mut ranges: Vec<(usize, Range<usize>)> = Vec::new();
        for index in from.0..=to.0 {
            for cell in &self.blocks[index].cells[self.selected_in(index)] {
                let Some(node) = cell.node.filter(|_| cell.kind != CellKind::Atom) else {
                    self.issue = Some(PROTECTED.into());
                    return;
                };
                let content = &projection.nodes[node].content;
                if cell.source.start < content.start || cell.source.end > content.end {
                    continue; // Spaces around the text need no formatting.
                }
                match ranges.last_mut() {
                    Some((last, range)) if *last == node && range.end == cell.source.start => {
                        range.end = cell.source.end;
                    }
                    _ => ranges.push((node, cell.source.clone())),
                }
            }
        }
        let mut edits = Vec::with_capacity(ranges.len());
        for (node, range) in ranges {
            let start = projection.nodes[node].content.start;
            let units = decoded_units(&source[start..range.start]);
            let length = decoded_units(&source[range]);
            match projection.format_patch(source, node, units..units + length, kind) {
                Ok(patch) => edits.push((patch.span, patch.replacement)),
                Err(error) => {
                    self.issue = Some(error.to_string());
                    return;
                }
            }
        }
        let Some((last, _)) = edits.last() else {
            return;
        };
        let grown: usize = edits.iter().map(|(_, text)| text.len()).sum();
        let shrunk: usize = edits.iter().map(|(range, _)| range.len()).sum();
        let caret = last.end + grown - shrunk;
        self.apply(editor, edits, caret, None, Check::Format, out);
    }

    fn selected_text(&self) -> String {
        let Some((from, to)) = self.selection() else {
            return String::new();
        };
        let parts: Vec<String> = (from.0..=to.0)
            .map(|index| self.blocks[index].text_of(self.selected_in(index)))
            .collect();
        parts.join("\n\n").replace('\u{a0}', " ")
    }

    fn vertical(&mut self, ui: &Ui, down: bool, page: Option<f32>, extend: bool) {
        let caret = self.caret_rect(ui, self.head);
        let x = self.goal.unwrap_or(caret.left());
        let distance = page.unwrap_or(0.0);
        let mut y = if down {
            caret.bottom() + distance
        } else {
            caret.top() - distance
        };
        let end = self
            .layout
            .last()
            .map_or(0.0, |placed| placed.rect.bottom());
        // Step over the space between blocks until another row is reached.
        let mut place = self.head;
        while (0.0..=end).contains(&y) {
            y += if down { 4.0 } else { -4.0 };
            place = self.hit(ui, pos2(x, y));
            let row = self.caret_rect(ui, place);
            if place != self.head
                && (down && row.top() >= caret.bottom() - 1.0
                    || !down && row.bottom() <= caret.top() + 1.0)
            {
                break;
            }
        }
        if !(0.0..=end).contains(&y) {
            let last = self.blocks.len() - 1;
            place = if down {
                (last, self.blocks[last].cells.len())
            } else {
                (0, 0)
            };
        }
        self.go(place, extend);
        self.goal = Some(x);
    }

    fn row_edge(&self, ui: &Ui, end: bool) -> Place {
        let block = &self.blocks[self.head.0];
        let galley = self.galley(ui, self.head.0);
        let cursor = CCursor::new(block.char_at(self.head.1));
        let edge = if end {
            galley.cursor_end_of_row(&cursor)
        } else {
            galley.cursor_begin_of_row(&cursor)
        };
        (self.head.0, block.cell_at(edge.index.0))
    }

    fn key(
        &mut self,
        ui: &Ui,
        editor: &mut SourceEditor,
        key: Key,
        modifiers: Modifiers,
        now: f64,
        out: &mut Vec<Action>,
    ) {
        let (command, shift) = (modifiers.command, modifiers.shift);
        let last = self.blocks.len() - 1;
        let end = (last, self.blocks[last].cells.len());
        match key {
            Key::ArrowLeft | Key::ArrowRight if command => {
                let place = self.row_edge(ui, key == Key::ArrowRight);
                self.go(place, shift);
            }
            Key::ArrowLeft | Key::ArrowRight => {
                let forward = key == Key::ArrowRight;
                let place = match self.selection() {
                    // Leaving a selection goes to its edge first.
                    Some((from, to)) if !shift => {
                        if forward {
                            to
                        } else {
                            from
                        }
                    }
                    _ => self.step(self.head, forward, modifiers.alt),
                };
                let (from, to) = (self.head.min(place), self.head.max(place));
                let atom = from.0 == to.0
                    && to.1 == from.1 + 1
                    && self.blocks[from.0].cells[from.1].kind == CellKind::Atom;
                // Moving onto a field selects it, so the keyboard can open it.
                self.go(place, shift || atom && self.selection().is_none());
            }
            Key::ArrowUp if command => self.go((0, 0), shift),
            Key::ArrowDown if command => self.go(end, shift),
            Key::ArrowUp | Key::ArrowDown => self.vertical(ui, key == Key::ArrowDown, None, shift),
            Key::PageUp | Key::PageDown => {
                let page = ui.clip_rect().height() * 0.8;
                self.vertical(ui, key == Key::PageDown, Some(page), shift);
            }
            Key::Home | Key::End => {
                let place = self.row_edge(ui, key == Key::End);
                self.go(place, shift);
            }
            Key::A if command => {
                self.go((0, 0), false);
                self.go(end, true);
                self.reveal = false;
            }
            Key::B if command => self.format(editor, NodeKind::Strong, out),
            Key::I if command => self.format(editor, NodeKind::Emphasis, out),
            Key::Z if command && shift => out.push(Action::Editor(EditorAction::Redo)),
            Key::Z if command => out.push(Action::Editor(EditorAction::Undo)),
            Key::S if command => out.push(Action::Editor(EditorAction::Save)),
            Key::Enter => self.enter(editor, out),
            Key::Backspace | Key::Delete => {
                let forward = key == Key::Delete;
                self.delete(editor, forward, modifiers.alt || command, now, out);
            }
            Key::Escape => {
                self.field = None;
                self.issue = None;
                self.anchor = self.head;
            }
            _ => {}
        }
    }

    fn events(&mut self, ui: &Ui, id: Id, editor: &mut SourceEditor, out: &mut Vec<Action>) {
        let filter = egui::EventFilter {
            tab: false,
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
                Event::Copy | Event::Cut if self.selection().is_some() => {
                    ui.copy_text(self.selected_text());
                    if event == Event::Cut {
                        self.insert(editor, "", None, out);
                    }
                }
                Event::Paste(text) => self.insert(editor, &text, None, out),
                Event::Text(text) if self.preedit.is_empty() && text != "\n" && text != "\r" => {
                    self.insert(editor, &text, Some(now), out);
                }
                Event::Ime(ImeEvent::Preedit { text, .. }) if owns_ime => {
                    if text != "\n" && text != "\r" {
                        self.preedit = text;
                    }
                }
                Event::Ime(ImeEvent::Commit(text)) if owns_ime => {
                    self.preedit.clear();
                    if !text.is_empty() && text != "\n" && text != "\r" {
                        self.insert(editor, &text, Some(now), out);
                    }
                }
                Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } if self.preedit.is_empty() => self.key(ui, editor, key, modifiers, now, out),
                _ => {}
            }
            // Positions below depend on the layout, so it follows every edit.
            self.arrange(ui);
        }
    }

    // --- Layout ---

    fn job(&self, index: usize, width: f32, palette: &Palette) -> LayoutJob {
        let block = &self.blocks[index];
        let (size, heading) = match block.kind {
            BlockKind::Heading(1) => (28.0, true),
            BlockKind::Heading(2) => (23.0, true),
            BlockKind::Heading(3) => (19.0, true),
            BlockKind::Heading(_) => (16.5, true),
            BlockKind::Setup | BlockKind::Caption => (13.5, false),
            _ => (15.5, false),
        };
        let format = |style: Style, atom: bool| {
            let font = if atom {
                FontId::monospace(size * 0.84)
            } else {
                document_font(size, style.bold || heading, style.italic)
            };
            TextFormat {
                font_id: font,
                color: if atom || block.kind == BlockKind::Setup {
                    palette.secondary
                } else {
                    palette.text
                },
                background: if atom {
                    palette.hover
                } else {
                    egui::Color32::TRANSPARENT
                },
                line_height: Some((size * 1.5).round()),
                ..Default::default()
            }
        };
        let mut job = LayoutJob::default();
        job.wrap.max_width = width.max(20.0);
        job.break_on_newline = false;
        let mut chars = block.text.chars();
        let mut run = String::new();
        let mut look = (Style::default(), false);
        for (at, cell) in block.cells.iter().enumerate() {
            let next = (cell.style, cell.kind == CellKind::Atom);
            if next != look && !run.is_empty() {
                job.append(&run, 0.0, format(look.0, look.1));
                run.clear();
            }
            look = next;
            let length = block.char_at(at + 1) - cell.at;
            run.extend(chars.by_ref().take(length));
        }
        // An empty block still needs the height of a line.
        job.append(&run, 0.0, format(look.0, look.1));
        job
    }

    fn galley(&self, ui: &Ui, index: usize) -> Arc<Galley> {
        let job = self.layout[index].job.clone();
        ui.fonts_mut(|fonts| fonts.layout_job(job))
    }

    /// Places every block, measuring only those whose content or width changed.
    fn arrange(&mut self, ui: &Ui) {
        let width = (ui.available_width() - 2.0 * MARGIN).clamp(120.0, MAX_WIDTH);
        let key = (self.version, width.to_bits(), ui.visuals().dark_mode);
        if self.layout_key == Some(key) {
            return;
        }
        let palette = Palette::of(ui.theme());
        let mut heights = HashMap::with_capacity(self.blocks.len());
        let mut layout: Vec<Placed> = Vec::with_capacity(self.blocks.len());
        let mut y = MARGIN / 2.0;
        let mut index = 0;
        while index < self.blocks.len() {
            let block = &self.blocks[index];
            let left = MARGIN + block.depth as f32 * INDENT;
            let room = width - block.depth as f32 * INDENT;
            // Cells of one table row share a height, and columns share the width.
            let row = |block: &Block| match block.kind {
                BlockKind::TableCell(table, row, _) => Some((table, row)),
                _ => None,
            };
            let mut count = 1;
            let mut columns = 1;
            if let Some((table, _)) = row(block) {
                count = self.blocks[index..]
                    .iter()
                    .take_while(|next| row(next) == row(block))
                    .count();
                let same = |next: &&Block| row(next).is_some_and(|(at, _)| at == table);
                let start = self.blocks[..index].iter().rev().take_while(same).count();
                columns = self.blocks[index - start..]
                    .iter()
                    .take_while(same)
                    .map(|next| match next.kind {
                        BlockKind::TableCell(_, _, column) => column + 1,
                        _ => 1,
                    })
                    .max()
                    .unwrap_or(1);
            }
            let table = row(block).is_some();
            let column = room / columns as f32;
            let padding = if table { CELL_PADDING } else { 0.0 };
            let mut tallest: f32 = 0.0;
            for at in 0..count {
                let job = self.job(index + at, column - 2.0 * padding, palette);
                let mut hasher = DefaultHasher::new();
                job.hash(&mut hasher);
                let hash = hasher.finish();
                let height = self.heights.get(&hash).copied().unwrap_or_else(|| {
                    ui.fonts_mut(|fonts| fonts.layout_job(job.clone())).size().y
                });
                heights.insert(hash, height);
                tallest = tallest.max(height + 2.0 * padding);
                let min = pos2(left + at as f32 * column + padding, y + padding);
                layout.push(Placed {
                    rect: Rect::from_min_size(min, vec2(column - 2.0 * padding, height)),
                    job,
                });
            }
            for placed in &mut layout[index..] {
                placed.rect.max.y = y + tallest - padding;
            }
            index += count;
            y += tallest;
            let next_same_table = self.blocks.get(index).is_some_and(|next| {
                table
                    && row(next).map(|(at, _)| at) == row(&self.blocks[index - 1]).map(|(at, _)| at)
            });
            let continues = self.blocks.get(index).is_some_and(|next| next.continues);
            if !next_same_table && !continues {
                y += 10.0;
            }
        }
        self.heights = heights;
        self.layout = layout;
        self.layout_key = Some(key);
    }

    /// The caret in document coordinates.
    fn caret_rect(&self, ui: &Ui, (index, cell): Place) -> Rect {
        let galley = self.galley(ui, index);
        let mut cursor = CCursor::new(self.blocks[index].char_at(cell));
        cursor.prefer_next_row = true;
        galley
            .pos_from_cursor(cursor)
            .translate(self.layout[index].rect.min.to_vec2())
    }

    fn hit(&self, ui: &Ui, point: Pos2) -> Place {
        let nearest = (0..self.layout.len()).min_by(|a, b| {
            let distance = |index: &usize| {
                let rect = self.layout[*index].rect;
                let down = (rect.top() - point.y).max(point.y - rect.bottom()).max(0.0);
                let across = (rect.left() - point.x).max(point.x - rect.right()).max(0.0);
                down * 100.0 + across
            };
            distance(a).total_cmp(&distance(b))
        });
        let index = nearest.unwrap_or(0);
        let local = point - self.layout[index].rect.min;
        let cursor = self.galley(ui, index).cursor_from_pos(local);
        (index, self.blocks[index].cell_at(cursor.index.0))
    }

    // --- Interface ---

    fn toolbar(
        &mut self,
        ui: &mut Ui,
        editor: &mut SourceEditor,
        palette: &Palette,
        out: &mut Vec<Action>,
    ) {
        ui.horizontal_wrapped(|ui| {
            let ready = !editor.read_only;
            let bold = egui::Button::new(RichText::new("Bold").strong());
            if ui
                .add_enabled(ready, bold)
                .on_hover_text("Command B")
                .clicked()
            {
                self.format(editor, NodeKind::Strong, out);
            }
            let italic = egui::Button::new(RichText::new("Italic").italics());
            if ui
                .add_enabled(ready, italic)
                .on_hover_text("Command I")
                .clicked()
            {
                self.format(editor, NodeKind::Emphasis, out);
            }
            if ui.button("Edit selection in Source").clicked() {
                out.push(Action::Source(self.exact_source()));
            }
            let status = if ready {
                "Source-preserving editing"
            } else {
                "Read only"
            };
            ui.label(RichText::new(status).color(palette.secondary));
        });
        if let Some(issue) = self.issue.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(issue).color(palette.error));
                if ui.button("Open exact source").clicked() {
                    out.push(Action::Source(self.exact_source()));
                }
                if ui.button("Dismiss").clicked() {
                    self.issue = None;
                }
            });
        }
    }

    fn inspector(
        &mut self,
        ui: &mut Ui,
        editor: &mut SourceEditor,
        palette: &Palette,
        out: &mut Vec<Action>,
    ) {
        let Some(mut field) = self.field.take() else {
            return;
        };
        let (title, help) = match field.kind {
            Some(NodeKind::InlineMath) => (
                "Inline math",
                "LaTeX math without the surrounding dollar signs.",
            ),
            Some(NodeKind::DisplayMath) => (
                "Display math",
                "LaTeX math without the surrounding environment.",
            ),
            Some(NodeKind::Citation) => (
                "Citation",
                "One or more bibliography keys, separated by commas.",
            ),
            Some(NodeKind::Reference) => ("Cross-reference", "The label this points to."),
            Some(NodeKind::Label) => ("Label", "The name that references use."),
            Some(NodeKind::Include) => ("Included file", "A path inside the project."),
            _ if field.source.start == 0 && self.blocks[0].kind == BlockKind::Setup => (
                "Document setup · preserved",
                "Packages and settings before the document text. Edit them in Source.",
            ),
            _ if field.value.starts_with('%') => ("Comment · preserved", "Edit it in Source."),
            _ => (
                "Custom LaTeX · preserved",
                "Visual editing keeps this exactly as written. Edit it in Source.",
            ),
        };
        let mut keep = true;
        let mut apply = false;
        egui::Frame::new()
            .fill(palette.chrome)
            .stroke(egui::Stroke::new(1.0, palette.border))
            .corner_radius(5)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let label = ui.strong(title);
                let editable = field.node.is_some() && !editor.read_only;
                if field.node.is_some() {
                    let input = egui::TextEdit::multiline(&mut field.value)
                        .code_editor()
                        .lock_focus(false)
                        .desired_rows(1)
                        .desired_width(f32::INFINITY);
                    let input = ui.add_enabled(editable, input).labelled_by(label.id);
                    apply = input.has_focus()
                        && ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Enter));
                } else {
                    let preview: String = field.value.chars().take(600).collect();
                    egui::ScrollArea::vertical()
                        .max_height(110.0)
                        .show(ui, |ui| {
                            ui.label(RichText::new(preview).monospace());
                        });
                }
                ui.label(RichText::new(help).color(palette.secondary));
                if let Some(error) = &field.error {
                    ui.label(RichText::new(error).color(palette.error));
                }
                ui.horizontal_wrapped(|ui| {
                    if field.node.is_some() {
                        apply |= ui
                            .add_enabled(editable, egui::Button::new("Apply"))
                            .clicked();
                    }
                    if ui.button("Edit exact source").clicked() {
                        out.push(Action::Source(field.source.clone()));
                    }
                    if field.kind == Some(NodeKind::Include)
                        && ui.button("Open included file").clicked()
                    {
                        out.push(Action::Include(field.value.trim().to_owned()));
                    }
                    keep = !ui.button("Close").clicked();
                });
            });
        ui.add_space(4.0);
        if apply && let (Some(node), Some((_, projection))) = (field.node, &self.projection) {
            match projection.edit_patch(node, field.value.trim()) {
                Ok(patch) => {
                    let caret = field.source.start
                        + (field.source.len() + patch.replacement.len() - patch.span.len());
                    let edits = vec![(patch.span, patch.replacement)];
                    self.apply(editor, edits, caret, None, Check::Field, out);
                    ui.memory_mut(|memory| memory.request_focus(Id::unique("visual-document")));
                    return;
                }
                Err(error) => field.error = Some(error.to_string()),
            }
        }
        if keep {
            self.field = Some(field);
        }
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        editor: &mut SourceEditor,
        palette: &Palette,
    ) -> Vec<Action> {
        let mut out = Vec::new();
        self.refresh(editor);
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(10, 0))
            .show(ui, |ui| {
                self.toolbar(ui, editor, palette, &mut out);
                self.inspector(ui, editor, palette, &mut out);
            });
        let id = Id::unique("visual-document");
        egui::ScrollArea::vertical()
            .id_salt("visual-scroll")
            .auto_shrink(false)
            .show_viewport(ui, |ui, viewport| {
                self.arrange(ui);
                let focused = ui.memory(|memory| memory.has_focus(id));
                if focused {
                    self.events(ui, id, editor, &mut out);
                }
                self.document(ui, id, editor, palette, viewport, focused);
            });
        out
    }

    fn document(
        &mut self,
        ui: &mut Ui,
        id: Id,
        editor: &SourceEditor,
        palette: &Palette,
        viewport: Rect,
        focused: bool,
    ) {
        let end = self
            .layout
            .last()
            .map_or(0.0, |placed| placed.rect.bottom());
        let size = vec2(ui.available_width(), (end + 120.0).max(viewport.height()));
        let (area, _) = ui.allocate_exact_size(size, Sense::hover());
        let origin = area.min.to_vec2();
        let visible = viewport.translate(origin).intersect(ui.clip_rect());
        let response = ui.interact(visible, id, Sense::click_and_drag());
        if response.hovered() {
            ui.set_cursor_icon(egui::CursorIcon::Text);
        }
        if let Some(position) = response.interact_pointer_pos() {
            self.pointer(ui, editor, &response, position - origin);
        }

        let painter = ui.painter().clone();
        let first = self
            .layout
            .partition_point(|placed| placed.rect.bottom() < viewport.top());
        let last = self
            .layout
            .partition_point(|placed| placed.rect.top() <= viewport.bottom());
        for index in first..last.max(first) {
            let block = &self.blocks[index];
            let rect = self.layout[index].rect.translate(origin);
            let mut galley = self.galley(ui, index);
            if let BlockKind::TableCell(..) = block.kind {
                let stroke = egui::Stroke::new(1.0, palette.border);
                let edge = rect.expand(CELL_PADDING);
                painter.rect_stroke(edge, 0.0, stroke, egui::StrokeKind::Middle);
            }
            if let Some(marker) = &block.marker {
                painter.text(
                    rect.min + vec2(-8.0, 3.0),
                    egui::Align2::RIGHT_TOP,
                    marker,
                    document_font(15.5, false, false),
                    palette.secondary,
                );
            }
            let selected = self.selected_in(index);
            if !selected.is_empty() {
                let range = CCursorRange::two(
                    CCursor::new(block.char_at(selected.start)),
                    CCursor::new(block.char_at(selected.end)),
                );
                egui::text_selection::visuals::paint_text_selection(
                    &mut galley,
                    ui.visuals(),
                    &range,
                    None,
                );
            }
            painter.galley(rect.min, galley, palette.text);
            let node = ui.interact(rect, id.with(("block", index)), Sense::hover());
            let role = match block.kind {
                BlockKind::Heading(_) => egui::accesskit::Role::Heading,
                BlockKind::Caption => egui::accesskit::Role::Caption,
                BlockKind::TableCell(..) => egui::accesskit::Role::Cell,
                _ if block.marker.is_some() => egui::accesskit::Role::ListItem,
                _ => egui::accesskit::Role::Paragraph,
            };
            ui.ctx().accesskit_node_builder(node.id, |node| {
                node.set_role(role);
                node.set_label(block.text.as_str());
                if let BlockKind::Heading(level) = block.kind {
                    node.set_level(usize::from(level));
                }
            });
        }

        let caret = self.caret_rect(ui, self.head).translate(origin);
        if focused {
            if self.selection().is_none() && !editor.read_only {
                let top = caret.center_top().round();
                let line = Rect::from_min_size(top - vec2(0.5, 0.0), vec2(1.5, caret.height()));
                painter.rect_filled(line, 0.0, palette.accent);
            }
            if !self.preedit.is_empty() {
                let font = document_font(15.5, false, false);
                let text = painter.layout_no_wrap(self.preedit.clone(), font, palette.text);
                let area = Rect::from_min_size(caret.min, text.size());
                painter.rect_filled(area, 0.0, palette.surface);
                let line = egui::Stroke::new(1.0, palette.text);
                painter.hline(area.x_range(), area.bottom(), line);
                painter.galley(caret.min, text, palette.text);
            }
            if !editor.read_only {
                ui.output_mut(|output| {
                    output.ime = Some(egui::output::IMEOutput {
                        purpose: egui::IMEPurpose::Normal,
                        rect: visible,
                        cursor_rect: caret,
                        should_interrupt_composition: false,
                    });
                });
            }
            let stroke = egui::Stroke::new(1.0, palette.accent);
            painter.rect_stroke(visible, 0.0, stroke, egui::StrokeKind::Inside);
        }
        if std::mem::take(&mut self.reveal) {
            ui.scroll_to_rect_animation(
                caret.expand2(vec2(0.0, 24.0)),
                None,
                egui::style::ScrollAnimation::none(),
            );
            ui.ctx().request_repaint();
        }
        if let Some((anchor, head)) = self.accessibility(ui, id, editor, origin) {
            self.go((self.head.0, anchor), false);
            self.go((self.head.0, head), true);
            ui.ctx().request_repaint();
        }
    }

    /// The paragraph with the caret is exposed as editable text; the others are readable nodes.
    /// Returns the cells between which a screen reader asked to select.
    fn accessibility(
        &self,
        ui: &Ui,
        id: Id,
        editor: &SourceEditor,
        origin: egui::Vec2,
    ) -> Option<(usize, usize)> {
        let active = ui.ctx().accesskit_node_builder(id, |node| {
            node.set_role(egui::accesskit::Role::MultilineTextInput);
            node.set_label("Visual document");
            node.set_description(
                "Arrow keys move and select fields. Enter opens a selected field. Tab leaves.",
            );
            if editor.read_only {
                node.set_read_only();
            }
        });
        active?;
        let block = &self.blocks[self.head.0];
        let anchor = match self.anchor.0.cmp(&self.head.0) {
            std::cmp::Ordering::Less => 0,
            std::cmp::Ordering::Equal => block.char_at(self.anchor.1),
            std::cmp::Ordering::Greater => block.char_at(block.cells.len()),
        };
        let head = block.char_at(self.head.1);
        let top = self.layout[self.head.0].rect.min.to_vec2() + origin;
        let galley = self.galley(ui, self.head.0);
        let selection = CCursorRange::two(CCursor::new(anchor), CCursor::new(head));
        ui.ctx()
            .accesskit_node_builder(id, |node| node.set_value(galley.text()));
        egui::text_selection::accesskit_text::update_accesskit_for_text_widget(
            ui.ctx(),
            id,
            Some(selection),
            egui::emath::TSTransform::from_translation(top),
            &galley,
        );
        let asked = asked_selection(ui, id, &galley, selection)?;
        let cell = |cursor: CCursor| block.cell_at(cursor.index.0);
        Some((cell(asked.secondary), cell(asked.primary)))
    }

    fn pointer(&mut self, ui: &Ui, editor: &SourceEditor, response: &egui::Response, point: Pos2) {
        let (pressed, shift) = ui.input(|i| (i.pointer.any_pressed(), i.modifiers.shift));
        if pressed {
            ui.memory_mut(|memory| {
                memory.request_focus(response.id);
                memory.interrupt_ime();
            });
            self.preedit.clear();
        }
        let place = self.hit(ui, point);
        let block = &self.blocks[place.0];
        if response.triple_clicked() {
            let end = block.cells.len();
            self.go((place.0, 0), false);
            self.go((place.0, end), true);
        } else if response.double_clicked() {
            let at = block.char_at(place.1);
            let byte = block
                .text
                .char_indices()
                .nth(at)
                .map_or(block.text.len(), |(at, _)| at);
            let word = word_at(&block.text, byte);
            let cell = |byte: usize| block.cell_at(block.text[..byte].chars().count());
            let (from, to) = (cell(word.start), cell(word.end));
            self.go((place.0, from), false);
            self.go((place.0, to), true);
        } else if pressed && !response.clicked() {
            self.go(place, shift);
            self.field = None;
        } else if response.clicked() {
            // A click on a field selects and opens it.
            let galley = self.galley(ui, place.0);
            let rect = self.layout[place.0].rect;
            let beside = [place.1.checked_sub(1), Some(place.1)];
            let atom = beside.into_iter().flatten().find(|at| {
                let Some(cell) = block.cells.get(*at) else {
                    return false;
                };
                let left = galley.pos_from_cursor(CCursor::new(cell.at));
                let right = galley.pos_from_cursor(CCursor::new(block.char_at(at + 1)));
                let inside = Rect::from_min_max(left.min, right.max);
                cell.kind == CellKind::Atom && inside.translate(rect.min.to_vec2()).contains(point)
            });
            if let Some(at) = atom {
                self.go((place.0, at), false);
                self.go((place.0, at + 1), true);
                self.open_field(editor, (place.0, at));
            }
        } else if response.dragged() {
            self.go(place, true);
        }
        self.reveal = response.dragged() && !pressed;
    }
}

#[cfg(test)]
impl VisualEditor {
    pub fn select_to(&mut self, source: usize) {
        self.head = self.locate(source);
        self.offset = None;
    }
    pub fn issue(&self) -> Option<&str> {
        self.issue.as_deref()
    }
}
