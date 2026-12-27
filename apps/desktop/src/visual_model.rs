//! Turns LaTeX source into blocks of displayed text, where every character knows its source range.
//!
//! Visual edits are source edits: a change to displayed characters becomes a change to exactly the
//! bytes they came from. Anything the parser protects is shown as one unit that cannot be typed in.

use openlatex_document::{Node, NodeKind, Projection, TokenKind};
use std::{cmp::Reverse, ops::Range};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellKind {
    Text,
    Space,
    /// A line ending inside a paragraph, shown as one space.
    Soft,
    /// A field or protected source, shown as one unit.
    Atom,
}

/// Longer paragraphs continue in another block at their next line ending, so that typing lays out
/// a bounded amount of text.
const MAX_BLOCK_CELLS: usize = 3000;

/// One caret step: a character, or a whole field.
#[derive(Clone, Debug)]
pub struct Cell {
    pub source: Range<usize>,
    /// Index of the first character in the text of the block.
    pub at: usize,
    pub kind: CellKind,
    pub style: Style,
    pub node: Option<usize>,
}

impl Cell {
    pub fn is_blank(&self) -> bool {
        matches!(self.kind, CellKind::Space | CellKind::Soft)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockKind {
    Paragraph,
    Heading(u8),
    Caption,
    /// Table number, row and column.
    TableCell(usize, usize, usize),
    /// Everything before `\begin{document}`.
    Setup,
    DisplayMath,
}

#[derive(Clone, Debug)]
pub struct Block {
    pub kind: BlockKind,
    pub depth: usize,
    pub marker: Option<String>,
    /// True if this is the rest of the paragraph in the block before.
    pub continues: bool,
    pub text: String,
    /// Characters in `text`.
    length: usize,
    pub cells: Vec<Cell>,
    /// Where text goes while the block is empty.
    pub home: usize,
}

impl Block {
    fn new(kind: BlockKind, depth: usize, home: usize) -> Self {
        Self {
            kind,
            depth,
            marker: None,
            continues: false,
            text: String::new(),
            length: 0,
            cells: Vec::new(),
            home,
        }
    }
    pub fn start(&self) -> usize {
        self.cells
            .first()
            .map_or(self.home, |cell| cell.source.start)
    }
    pub fn end(&self) -> usize {
        self.cells.last().map_or(self.home, |cell| cell.source.end)
    }
    /// Character index of a caret position.
    pub fn char_at(&self, cell: usize) -> usize {
        self.cells.get(cell).map_or(self.length, |cell| cell.at)
    }
    /// The caret position nearest to a character index.
    pub fn cell_at(&self, char: usize) -> usize {
        let after = self.cells.partition_point(|cell| cell.at < char);
        if after == 0 || self.char_at(after) == char {
            return after;
        }
        // Inside a unit: take the closer edge.
        let (from, to) = (self.char_at(after - 1), self.char_at(after));
        if char - from < to - char {
            after - 1
        } else {
            after
        }
    }
    pub fn text_of(&self, cells: Range<usize>) -> String {
        let from = self.char_at(cells.start);
        let to = self.char_at(cells.end);
        self.text.chars().skip(from).take(to - from).collect()
    }
    fn push(&mut self, shown: &str, mut cell: Cell) {
        cell.at = self.length;
        self.length += shown.chars().count();
        self.text.push_str(shown);
        self.cells.push(cell);
    }
}

/// Literal source as displayed characters, with the bytes each one came from.
fn decode(source: &str, base: usize) -> Vec<(char, Range<usize>)> {
    let mut result = Vec::with_capacity(source.len());
    let mut at = 0;
    while let Some(c) = source[at..].chars().next() {
        let rest = &source[at..];
        let named = [
            ("\\textbackslash{}", '\\'),
            ("\\textasciicircum{}", '^'),
            ("\\textasciitilde{}", '~'),
        ];
        let (shown, length) = if c != '\\' {
            (if c == '~' { '\u{a0}' } else { c }, c.len_utf8())
        } else if let Some((name, shown)) = named.iter().find(|(name, _)| rest.starts_with(name)) {
            (*shown, name.len())
        } else {
            let escaped = rest[1..].chars().next().unwrap_or('\\');
            (escaped, 1 + escaped.len_utf8())
        };
        let length = length.min(rest.len());
        result.push((shown, base + at..base + at + length));
        at += length;
    }
    result
}

/// UTF-16 length of the decoded form of literal source.
pub fn decoded_units(source: &str) -> usize {
    decode(source, 0).iter().map(|(c, _)| c.len_utf16()).sum()
}

fn blank_lines(space: &str) -> bool {
    space.matches('\n').count() > 1
}

/// Start of the document body, if this file has one.
fn setup_end(source: &str, projection: &Projection) -> Option<usize> {
    let marker = "{document}";
    let end = projection
        .tokens
        .iter()
        .filter(|token| token.kind == TokenKind::Command)
        .find(|token| {
            &source[token.span.clone()] == "\\begin" && source[token.span.end..].starts_with(marker)
        })
        .map(|token| token.span.end + marker.len())?;
    let swallowed = |node: &Node| node.source.start < end && node.source.end > end;
    (!projection.nodes.iter().any(swallowed)).then_some(end)
}

struct Builder<'a> {
    source: &'a str,
    nodes: Vec<&'a Node>,
    next: usize,
    blocks: Vec<Block>,
    current: Block,
    /// Open lists; the number is the count of items so far for numbered ones.
    lists: Vec<Option<usize>>,
    tables: usize,
}

/// The blocks of a document. `caret` keeps an empty paragraph open at that source offset.
pub fn build(source: &str, projection: &Projection, caret: Option<usize>) -> Vec<Block> {
    let setup = setup_end(source, projection);
    let start = setup.unwrap_or(0);
    let mut nodes: Vec<&Node> = projection
        .nodes
        .iter()
        .filter(|node| node.source.start >= start)
        .collect();
    nodes.sort_by_key(|node| (node.source.start, Reverse(node.source.end)));
    let mut builder = Builder {
        source,
        nodes,
        next: 0,
        blocks: Vec::new(),
        current: Block::new(BlockKind::Paragraph, 0, start),
        lists: Vec::new(),
        tables: 0,
    };
    if let Some(end) = setup {
        let mut block = Block::new(BlockKind::Setup, 0, 0);
        let cell = Cell {
            source: 0..end,
            at: 0,
            kind: CellKind::Atom,
            style: Style::default(),
            node: None,
        };
        block.push("Document setup · preserved", cell);
        builder.blocks.push(block);
    }
    builder.walk(start..source.len(), Style::default());
    builder.flush();
    let mut blocks = builder.blocks;
    let body = blocks.iter().any(|block| block.kind != BlockKind::Setup);
    let first = &source[start..];
    let line = start + first.find('\n').map_or(0, |at| at + 1);
    let first_line = if source[start..line].trim().is_empty() {
        line
    } else {
        start
    };
    if let Some(home) = caret.or((!body).then_some(first_line))
        && home >= start
        && let Some(at) = open_paragraph(source, projection, &blocks, home, !body)
    {
        blocks.insert(at, Block::new(BlockKind::Paragraph, 0, home));
    }
    blocks
}

/// Index for an empty paragraph at `home`, when that place is blank and belongs to no block.
fn open_paragraph(
    source: &str,
    projection: &Projection,
    blocks: &[Block],
    home: usize,
    only: bool,
) -> Option<usize> {
    let at = blocks.partition_point(|block| block.end() < home);
    if blocks.get(at).is_some_and(|block| block.start() <= home) {
        return None;
    }
    let prose = projection.nodes.iter().any(|node| {
        node.kind == NodeKind::Prose && node.source.start <= home && home <= node.source.end
    });
    if !prose || !source.is_char_boundary(home) {
        return None;
    }
    let attached = |range: Range<usize>| {
        let between = &source[range];
        between.trim().is_empty() && !blank_lines(between)
    };
    let before = at
        .checked_sub(1)
        .is_some_and(|before| attached(blocks[before].end()..home));
    let after = blocks
        .get(at)
        .is_some_and(|block| attached(home..block.start()));
    (only || !(before || after)).then_some(at)
}

impl Builder<'_> {
    fn walk(&mut self, range: Range<usize>, style: Style) {
        let mut position = range.start;
        while let Some(node) = self.nodes.get(self.next).copied() {
            if node.source.start >= range.end && !node.source.is_empty()
                || node.source.start > range.end
            {
                break;
            }
            self.next += 1;
            if node.source.start < position {
                continue;
            }
            self.gap(position..node.source.start);
            position = node.source.end;
            self.node(node, style);
        }
        self.gap(position..range.end);
    }

    fn inline(&self) -> bool {
        matches!(
            self.current.kind,
            BlockKind::Heading(_) | BlockKind::Caption | BlockKind::TableCell(..)
        )
    }

    fn node(&mut self, node: &Node, style: Style) {
        match node.kind {
            NodeKind::Prose | NodeKind::TableCell => {
                self.space(node.source.start..node.content.start, node.id, style);
                self.literal(node, style);
                self.space(node.content.end..node.source.end, node.id, style);
            }
            NodeKind::Emphasis | NodeKind::Strong => {
                let mut style = style;
                match node.kind {
                    NodeKind::Strong => style.bold = true,
                    _ => style.italic = true,
                }
                self.contents(node, style);
            }
            NodeKind::Heading | NodeKind::Caption => {
                let kind = if node.kind == NodeKind::Caption {
                    BlockKind::Caption
                } else {
                    BlockKind::Heading(self.heading_level(node))
                };
                // A caption inside a table cell or heading stays part of it.
                if self.inline() {
                    self.contents(node, style);
                    return;
                }
                self.flush();
                self.current = Block::new(kind, self.lists.len(), node.content.start);
                self.contents(node, style);
                self.flush();
            }
            NodeKind::ListItem => {
                self.flush();
                let head = node.source.start + "\\item".len();
                let first = self
                    .nodes
                    .get(self.next)
                    .map_or(node.content.start, |child| child.source.start)
                    .clamp(head, node.source.end);
                let label = self.source[head..first].trim();
                let label = label
                    .strip_prefix('[')
                    .and_then(|label| label.strip_suffix(']'));
                let marker = match (label, self.lists.last_mut()) {
                    (Some(label), _) => label.to_owned(),
                    (None, Some(Some(count))) => {
                        *count += 1;
                        format!("{count}.")
                    }
                    _ => "•".to_owned(),
                };
                self.current.marker = Some(marker);
                self.current.home = node.content.start;
                self.walk(first..node.source.end, style);
                self.flush();
            }
            NodeKind::Figure => {
                self.flush();
                self.walk(node.source.clone(), style);
                self.flush();
            }
            NodeKind::DisplayMath => {
                let alone = !self.inline();
                if alone {
                    self.flush();
                    self.current.kind = BlockKind::DisplayMath;
                }
                self.atom(node.source.clone(), Some(node), style);
                // Labels inside the equation stay reachable next to it.
                while let Some(label) = self.nodes.get(self.next).copied()
                    && label.source.end <= node.source.end
                    && !label.source.is_empty()
                {
                    self.next += 1;
                    self.atom(label.source.clone(), Some(label), style);
                }
                if alone {
                    self.flush();
                }
            }
            NodeKind::InlineMath
            | NodeKind::Citation
            | NodeKind::Reference
            | NodeKind::Label
            | NodeKind::Include
            | NodeKind::Protected => self.atom(node.source.clone(), Some(node), style),
        }
    }

    fn heading_level(&self, node: &Node) -> u8 {
        let command = self.source[node.source.clone()].trim_start_matches('\\');
        let end = command
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(command.len());
        match &command[..end] {
            "part" | "chapter" => 1,
            "section" => 2,
            "subsection" => 3,
            "subsubsection" => 4,
            _ => 5,
        }
    }

    fn contents(&mut self, node: &Node, style: Style) {
        if node.editable {
            self.literal(node, style);
        } else {
            self.walk(node.content.clone(), style);
        }
    }

    fn literal(&mut self, node: &Node, style: Style) {
        let mut cells = decode(&self.source[node.content.clone()], node.content.start)
            .into_iter()
            .peekable();
        while let Some((c, range)) = cells.next() {
            if c.is_whitespace() && c != '\u{a0}' {
                let mut end = range.end;
                while let Some((_, next)) =
                    cells.next_if(|(c, _)| c.is_whitespace() && *c != '\u{a0}')
                {
                    end = next.end;
                }
                self.space(range.start..end, node.id, style);
            } else {
                self.character(c, range, CellKind::Text, node.id, style);
            }
        }
    }

    fn character(
        &mut self,
        c: char,
        source: Range<usize>,
        kind: CellKind,
        node: usize,
        style: Style,
    ) {
        let cell = Cell {
            source,
            at: 0,
            kind,
            style,
            node: Some(node),
        };
        self.current.push(c.encode_utf8(&mut [0; 4]), cell);
    }

    fn space(&mut self, range: Range<usize>, node: usize, style: Style) {
        let text = &self.source[range.clone()];
        let line = text.find(['\r', '\n']).unwrap_or(text.len());
        for (at, c) in text[..line].char_indices() {
            let start = range.start + at;
            self.character(
                ' ',
                start..start + c.len_utf8(),
                CellKind::Space,
                node,
                style,
            );
        }
        if line == text.len() {
            return;
        }
        if blank_lines(text) && !self.inline() {
            self.flush();
        } else if self.current.cells.len() >= MAX_BLOCK_CELLS && !self.inline() {
            self.flush();
            self.current.continues = true;
        } else {
            self.character(
                ' ',
                range.start + line..range.end,
                CellKind::Soft,
                node,
                style,
            );
        }
    }

    fn atom(&mut self, source: Range<usize>, node: Option<&Node>, style: Style) {
        let raw = &self.source[source.clone()];
        let value = node.and_then(|node| node.text.as_deref()).unwrap_or(raw);
        let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
        let limit = if self.current.kind == BlockKind::DisplayMath {
            200
        } else {
            48
        };
        let mut value: String = match value.char_indices().nth(limit) {
            Some((end, _)) => format!("{}…", &value[..end]),
            None => value,
        };
        value = match node.map(|node| node.kind) {
            Some(NodeKind::Citation) => format!("[{value}]"),
            Some(NodeKind::Reference) => format!("→ {value}"),
            Some(NodeKind::Label) => format!("label: {value}"),
            Some(NodeKind::Include) => format!("file: {value}"),
            _ if value.is_empty() => "empty".into(),
            _ => value,
        };
        let cell = Cell {
            source,
            at: 0,
            kind: CellKind::Atom,
            style,
            node: node.map(|node| node.id),
        };
        // Non-breaking edges give the unit some room inside its background.
        self.current.push(&format!("\u{a0}{value}\u{a0}"), cell);
    }

    /// Source between nodes: environment boundaries, table separators, or unknown structure.
    fn gap(&mut self, range: Range<usize>) {
        let raw = &self.source[range.clone()];
        let text = raw.trim();
        if text.is_empty() {
            return;
        }
        let environment = |command: &str| {
            let name = text.strip_prefix(command)?.trim_start().strip_prefix('{')?;
            name.split_once('}').map(|(name, _)| name)
        };
        if let BlockKind::TableCell(table, row, column) = self.current.kind {
            let next = match text {
                "&" => Some((row, column + 1)),
                "\\\\" => Some((row + 1, 0)),
                _ => None,
            };
            if let Some((row, column)) = next {
                self.flush();
                let kind = BlockKind::TableCell(table, row, column);
                self.current = Block::new(kind, self.lists.len(), range.end);
                return;
            }
        }
        if let Some(name) = environment("\\begin") {
            self.flush();
            match name {
                "enumerate" => self.lists.push(Some(0)),
                "itemize" | "description" => self.lists.push(None),
                "tabular" | "tabular*" => {
                    self.tables += 1;
                    let kind = BlockKind::TableCell(self.tables, 0, 0);
                    self.current = Block::new(kind, self.lists.len(), range.end);
                }
                _ => {}
            }
            return;
        }
        if let Some(name) = environment("\\end") {
            if name.starts_with("tabular") {
                self.end_table();
            } else {
                self.flush();
            }
            if matches!(name, "itemize" | "enumerate" | "description") {
                self.lists.pop();
            }
            self.current = Block::new(BlockKind::Paragraph, self.lists.len(), range.end);
            return;
        }
        self.atom(range, None, Style::default());
    }

    /// Drops the row that a final `\\` opens, unless something was written there.
    fn end_table(&mut self) {
        let blank = self.current.text.trim().is_empty();
        if matches!(self.current.kind, BlockKind::TableCell(_, row, 0) if row > 0 && blank) {
            self.current.kind = BlockKind::Paragraph;
        }
        self.flush();
    }

    fn flush(&mut self) {
        let end = self.current.end();
        let next = Block::new(BlockKind::Paragraph, self.lists.len(), end);
        let mut block = std::mem::replace(&mut self.current, next);
        block.depth = self.lists.len();
        while block
            .cells
            .last()
            .is_some_and(|cell| cell.kind == CellKind::Soft)
        {
            block.cells.pop();
            block.text.pop();
            block.length -= 1;
        }
        let lead = block
            .cells
            .iter()
            .take_while(|cell| cell.is_blank())
            .count();
        if lead > 0 && lead == block.cells.len() {
            // Text typed into a blank table cell goes where its spaces begin.
            block.home = block.cells[0].source.start;
        }
        block.text.drain(..lead);
        block.cells.drain(..lead);
        block.length -= lead;
        for cell in &mut block.cells {
            cell.at -= lead;
        }
        let kept = block.marker.is_some()
            || !matches!(block.kind, BlockKind::Paragraph | BlockKind::DisplayMath);
        if !block.cells.is_empty() || kept {
            self.blocks.push(block);
        }
    }
}

/// Fields, protected source and, when `structure` is set, structural commands of a document.
/// Typing must leave these as they are.
pub fn fixed_parts<'a>(
    source: &'a str,
    projection: &Projection,
    structure: bool,
) -> Vec<(NodeKind, &'a str)> {
    projection
        .nodes
        .iter()
        .filter_map(|node| match node.kind {
            NodeKind::Prose | NodeKind::TableCell => None,
            NodeKind::Heading
            | NodeKind::Caption
            | NodeKind::ListItem
            | NodeKind::Figure
            | NodeKind::Strong
            | NodeKind::Emphasis => structure.then_some((node.kind, "")),
            kind => Some((kind, &source[node.source.clone()])),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use openlatex_document::{escape_literal, project};

    fn blocks(source: &str) -> Vec<Block> {
        build(source, &project(source, 0), None)
    }

    fn shown(source: &str) -> Vec<String> {
        blocks(source).into_iter().map(|block| block.text).collect()
    }

    #[test]
    fn decoding_matches_the_parser_and_escaping() {
        let text = "50% & a_b {x} \\ ^ ~ # $ é😀";
        let escaped = escape_literal(text);
        let decoded: String = decode(&escaped, 0).iter().map(|(c, _)| *c).collect();
        assert_eq!(decoded, text);
        assert_eq!(decoded_units(&escaped), text.encode_utf16().count());
    }

    #[test]
    fn paragraphs_split_at_blank_lines_and_join_soft_lines() {
        assert_eq!(shown("One\ntwo.\r\n\r\nThree"), ["One two.", "Three"]);
        assert_eq!(shown("Typed \n\nNext"), ["Typed ", "Next"]);
    }

    #[test]
    fn structure_becomes_blocks_and_the_end_marker_is_hidden() {
        let source = "\\documentclass{article}\n\\begin{document}\n\\section{A \\emph{b}}\n\
            \\begin{enumerate}\n\\item One\n\\item Two $x$\n\\end{enumerate}\n\
            \\begin{tabular}{ll}\na & b \\\\\n & \\textbf{d} \\\\\n\\end{tabular}\nEnd.\n\\end{document}\n";
        let found = blocks(source);
        let text: Vec<&str> = found.iter().map(|block| block.text.as_str()).collect();
        assert_eq!(
            text,
            [
                "Document setup · preserved",
                "A b",
                "One",
                "Two \u{a0}x\u{a0}",
                "a",
                "b ",
                "",
                "d ",
                "End."
            ]
            .map(|text| if text == "a" { "a " } else { text })
        );
        assert_eq!(found[1].kind, BlockKind::Heading(2));
        assert_eq!(found[2].marker.as_deref(), Some("1."));
        assert_eq!(found[3].marker.as_deref(), Some("2."));
        assert_eq!(found[7].kind, BlockKind::TableCell(1, 1, 1));
        assert!(found[7].cells[0].style.bold);
    }

    #[test]
    fn an_empty_document_and_an_open_paragraph_have_a_place_to_type() {
        let source = "\\documentclass{article}\n\\begin{document}\n\n\\end{document}\n";
        let found = blocks(source);
        assert_eq!(found.len(), 2);
        assert_eq!(found[1].home, source.find("\n\\end").unwrap());

        let source = "One\n\n\n\nTwo";
        let found = build(source, &project(source, 0), Some(5));
        assert_eq!(found.len(), 3);
        assert_eq!(found[1].home, 5);
        // Trailing space of a paragraph is not a new paragraph.
        let source = "One \n\nTwo";
        assert_eq!(build(source, &project(source, 0), Some(4)).len(), 2);
    }

    /// Every fixture: cells are in order, never overlap, and text cells decode to what is shown.
    #[test]
    fn cells_map_back_to_the_source_of_every_fixture() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
        let mut folders = vec![root];
        let mut checked = 0;
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                    continue;
                }
                let Ok(source) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let mut last = 0;
                for block in blocks(&source) {
                    let shown: Vec<char> = block.text.chars().collect();
                    for cell in &block.cells {
                        let label = cell.kind == CellKind::Atom && cell.source.end <= last;
                        assert!(label || cell.source.start >= last, "{path:?}");
                        last = last.max(cell.source.end);
                        if cell.kind == CellKind::Text {
                            let raw = &source[cell.source.clone()];
                            assert_eq!(shown[cell.at], decode(raw, 0)[0].0);
                        }
                    }
                }
                checked += 1;
            }
        }
        assert!(checked > 10);
    }
}
