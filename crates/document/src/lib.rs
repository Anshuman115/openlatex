use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fmt, ops::Range};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditError(pub &'static str);

impl fmt::Display for EditError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}
impl std::error::Error for EditError {}

pub fn utf16_to_utf8(text: &str, offset: usize) -> Result<usize, EditError> {
    let mut units = 0;
    for (byte, character) in text.char_indices() {
        if units == offset {
            return Ok(byte);
        }
        units += character.len_utf16();
        if units > offset {
            return Err(EditError("Position splits a UTF-16 surrogate pair."));
        }
    }
    if units == offset {
        Ok(text.len())
    } else {
        Err(EditError("Position exceeds the source length."))
    }
}

pub fn utf8_to_utf16(text: &str, offset: usize) -> Result<usize, EditError> {
    if !text.is_char_boundary(offset) {
        return Err(EditError("Position is not a UTF-8 character boundary."));
    }
    Ok(text[..offset].encode_utf16().count())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Prose,
    Heading,
    Emphasis,
    Strong,
    ListItem,
    InlineMath,
    DisplayMath,
    TableCell,
    Figure,
    Caption,
    Citation,
    Reference,
    Label,
    Include,
    Protected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub id: usize,
    pub kind: NodeKind,
    pub source: Range<usize>,
    pub content: Range<usize>,
    pub editable: bool,
    pub text: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenKind {
    Text,
    Command,
    Comment,
    OpenGroup,
    CloseGroup,
    Math,
    Alignment,
    Special,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Projection {
    pub revision: u64,
    pub source_hash: [u8; 32],
    pub nodes: Vec<Node>,
    pub tokens: Vec<Token>,
}

pub struct SourcePatch {
    pub span: Range<usize>,
    pub replacement: String,
}

pub fn project(source: &str, revision: u64) -> Projection {
    let mut parser = Parser {
        text: source,
        nodes: Vec::new(),
        depth: 0,
        definitions: Vec::new(),
    };
    parser.region(0..source.len(), false);
    Projection {
        revision,
        source_hash: Sha256::digest(source.as_bytes()).into(),
        nodes: parser.nodes,
        tokens: tokenize(source),
    }
}

impl Projection {
    pub fn edit_patch(&self, id: usize, replacement: &str) -> Result<SourcePatch, EditError> {
        let node = self
            .nodes
            .get(id)
            .ok_or(EditError("The source target does not exist."))?;
        if !node.editable {
            return Err(EditError(
                "This construct is protected. Edit its exact source instead.",
            ));
        }
        let replacement = match node.kind {
            NodeKind::InlineMath | NodeKind::DisplayMath => {
                if !valid_math(replacement) {
                    return Err(EditError(
                        "Math must have balanced groups and cannot contain document or execution commands.",
                    ));
                }
                replacement.to_owned()
            }
            NodeKind::Citation | NodeKind::Reference | NodeKind::Label | NodeKind::Include => {
                if replacement.is_empty()
                    || !replacement
                        .chars()
                        .all(|c| c.is_alphanumeric() || "-_:./,+".contains(c))
                {
                    return Err(EditError(
                        "The identifier contains unsupported LaTeX syntax.",
                    ));
                }
                if node.kind == NodeKind::Include
                    && (replacement.starts_with('/')
                        || replacement.split('/').any(|part| part == ".."))
                {
                    return Err(EditError("Included paths must stay inside the project."));
                }
                replacement.to_owned()
            }
            _ => escape_literal(replacement),
        };
        Ok(SourcePatch {
            span: node.content.clone(),
            replacement,
        })
    }

    pub fn format_patch(
        &self,
        source: &str,
        id: usize,
        selection: Range<usize>,
        kind: NodeKind,
    ) -> Result<SourcePatch, EditError> {
        if !matches!(kind, NodeKind::Strong | NodeKind::Emphasis) {
            return Err(EditError(
                "The requested literal formatting is not supported.",
            ));
        }
        let node = self
            .nodes
            .get(id)
            .ok_or(EditError("The source target does not exist."))?;
        if !node.editable
            || !matches!(
                node.kind,
                NodeKind::Prose
                    | NodeKind::Heading
                    | NodeKind::Emphasis
                    | NodeKind::Strong
                    | NodeKind::ListItem
                    | NodeKind::TableCell
                    | NodeKind::Caption
            )
        {
            return Err(EditError(
                "Select editable literal text before applying formatting.",
            ));
        }
        if selection.start >= selection.end {
            return Err(EditError("Select text before applying formatting."));
        }
        let payload = source
            .get(node.content.clone())
            .ok_or(EditError("The source range is invalid."))?;
        let from = literal_offset(payload, selection.start)?;
        let to = literal_offset(payload, selection.end)?;
        if node.kind == kind {
            let prefix = &source[node.source.start..node.content.start];
            let suffix = &source[node.content.end..node.source.end];
            let mut replacement =
                String::with_capacity(payload.len() + prefix.len() + suffix.len());
            if from > 0 {
                replacement.push_str(prefix);
                replacement.push_str(&payload[..from]);
                replacement.push_str(suffix);
            }
            replacement.push_str(&payload[from..to]);
            if to < payload.len() {
                replacement.push_str(prefix);
                replacement.push_str(&payload[to..]);
                replacement.push_str(suffix);
            }
            return Ok(SourcePatch {
                span: node.source.clone(),
                replacement,
            });
        }
        let command = if kind == NodeKind::Strong {
            "\\textbf{"
        } else {
            "\\emph{"
        };
        let mut replacement = String::with_capacity(command.len() + to - from + 1);
        replacement.push_str(command);
        replacement.push_str(&payload[from..to]);
        replacement.push('}');
        Ok(SourcePatch {
            span: node.content.start + from..node.content.start + to,
            replacement,
        })
    }
}

pub struct Document {
    source: String,
    revision: u64,
}

impl Document {
    pub fn new(source: String) -> Self {
        Self {
            source,
            revision: 0,
        }
    }
    pub fn source(&self) -> &str {
        &self.source
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn source_hash(&self) -> [u8; 32] {
        Sha256::digest(self.source.as_bytes()).into()
    }

    pub fn projection(&self) -> Projection {
        project(&self.source, self.revision)
    }

    pub fn edit_node(
        &mut self,
        expected: u64,
        id: usize,
        replacement: &str,
    ) -> Result<(), EditError> {
        if self.revision != expected {
            return Err(EditError(
                "The projection is stale. Refresh before editing.",
            ));
        }
        let patch = self.projection().edit_patch(id, replacement)?;
        self.replace(expected, patch.span, &patch.replacement)
    }

    pub fn replace(
        &mut self,
        expected: u64,
        span: Range<usize>,
        replacement: &str,
    ) -> Result<(), EditError> {
        if self.revision != expected {
            return Err(EditError("The source revision is stale."));
        }
        if span.start > span.end
            || !self.source.is_char_boundary(span.start)
            || !self.source.is_char_boundary(span.end)
        {
            return Err(EditError("The source range is invalid."));
        }
        let next = self
            .revision
            .checked_add(1)
            .ok_or(EditError("The revision counter is exhausted."))?;
        self.source
            .try_reserve(replacement.len().saturating_sub(span.len()))
            .map_err(|_| EditError("The edit exceeds available memory."))?;
        self.source.replace_range(span, replacement);
        self.revision = next;
        Ok(())
    }
}

pub fn escape_literal(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => result.push_str("\\textbackslash{}"),
            '{' | '}' | '%' | '&' | '#' | '$' | '_' => {
                result.push('\\');
                result.push(c);
            }
            '^' => result.push_str("\\textasciicircum{}"),
            '~' => result.push_str("\\textasciitilde{}"),
            _ => result.push(c),
        }
    }
    result
}

fn literal(text: &str) -> Option<String> {
    let mut result = String::with_capacity(text.len());
    let mut position = 0;
    while position < text.len() {
        let c = text[position..].chars().next()?;
        if c == '\\' {
            let end = command_end(text, position);
            let command = &text[position + 1..end];
            match command {
                "{" | "}" | "%" | "&" | "#" | "$" | "_" => result.push_str(command),
                "textbackslash" | "textasciicircum" | "textasciitilde"
                    if text[end..].starts_with("{}") =>
                {
                    result.push(match command {
                        "textbackslash" => '\\',
                        "textasciicircum" => '^',
                        _ => '~',
                    });
                    position = end + 2;
                    continue;
                }
                _ => return None,
            }
            position = end;
        } else {
            if "{}%$&#^_".contains(c) {
                return None;
            }
            result.push(if c == '~' { '\u{a0}' } else { c });
            position += c.len_utf8();
        }
    }
    Some(result)
}

fn literal_offset(text: &str, offset: usize) -> Result<usize, EditError> {
    let mut units = 0;
    let mut position = 0;
    while position < text.len() {
        if units == offset {
            return Ok(position);
        }
        let c = text[position..].chars().next().expect("character boundary");
        let width = if c == '\\' {
            let end = command_end(text, position);
            match &text[position + 1..end] {
                "{" | "}" | "%" | "&" | "#" | "$" | "_" => position = end,
                "textbackslash" | "textasciicircum" | "textasciitilde"
                    if text[end..].starts_with("{}") =>
                {
                    position = end + 2
                }
                _ => {
                    return Err(EditError(
                        "The selection crosses unsupported source syntax.",
                    ));
                }
            }
            1
        } else {
            position += c.len_utf8();
            c.len_utf16()
        };
        units += width;
        if units > offset {
            return Err(EditError("The selection splits a UTF-16 surrogate pair."));
        }
    }
    if units == offset {
        Ok(position)
    } else {
        Err(EditError(
            "The literal selection exceeds its source payload.",
        ))
    }
}

fn valid_math(text: &str) -> bool {
    let mut depth = 0usize;
    let mut position = 0;
    while position < text.len() {
        match text.as_bytes()[position] {
            b'\\' => {
                let end = command_end(text, position);
                if matches!(
                    &text[position + 1..end],
                    "begin"
                        | "end"
                        | "input"
                        | "include"
                        | "write"
                        | "openout"
                        | "read"
                        | "catcode"
                        | "directlua"
                        | "label"
                ) {
                    return false;
                }
                position = end;
            }
            b'{' => {
                depth += 1;
                position += 1;
            }
            b'}' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
                position += 1;
            }
            b'$' | b'%' => return false,
            _ => {
                position += text[position..]
                    .chars()
                    .next()
                    .expect("character boundary")
                    .len_utf8()
            }
        }
    }
    depth == 0
}

fn command_end(text: &str, start: usize) -> usize {
    let mut end = start + 1;
    while end < text.len()
        && (text.as_bytes()[end].is_ascii_alphabetic() || text.as_bytes()[end] == b'@')
    {
        end += 1;
    }
    if end == start + 1 && end < text.len() {
        end += text[end..]
            .chars()
            .next()
            .expect("character boundary")
            .len_utf8();
    }
    end
}

fn comment_end(text: &str, start: usize) -> usize {
    text[start..]
        .find('\n')
        .map_or(text.len(), |length| start + length)
}

fn group(text: &str, start: usize, open: u8, close: u8, limit: usize) -> Option<Range<usize>> {
    if start >= limit || text.as_bytes()[start] != open {
        return None;
    }
    let mut depth = 1;
    let mut position = start + 1;
    while position < limit {
        let c = text.as_bytes()[position];
        if c == b'\\' {
            position = command_end(text, position).min(limit);
            continue;
        }
        if c == b'%' {
            position = comment_end(text, position).min(limit);
            continue;
        }
        if open == b'[' && c == b'{' {
            position = group(text, position, b'{', b'}', limit)?.end + 1;
            continue;
        }
        if c == open {
            depth += 1;
        }
        if c == close {
            depth -= 1;
            if depth == 0 {
                return Some(start + 1..position);
            }
        }
        position += 1;
    }
    None
}

fn spaces(text: &str, mut position: usize, end: usize) -> usize {
    while position < end && text.as_bytes()[position].is_ascii_whitespace() {
        position += 1;
    }
    position
}

fn trimmed(text: &str, range: Range<usize>) -> Range<usize> {
    let slice = &text[range.clone()];
    let start = range.start + slice.len() - slice.trim_start().len();
    let end = range.end - (slice.len() - slice.trim_end().len());
    start..end.max(start)
}

fn tokenize(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut position = 0;
    while position < text.len() {
        let start = position;
        let kind = match text.as_bytes()[position] {
            b'\\' => {
                position = command_end(text, position);
                TokenKind::Command
            }
            b'%' => {
                position = comment_end(text, position);
                TokenKind::Comment
            }
            b'{' => {
                position += 1;
                TokenKind::OpenGroup
            }
            b'}' => {
                position += 1;
                TokenKind::CloseGroup
            }
            b'$' => {
                position += 1;
                TokenKind::Math
            }
            b'&' => {
                position += 1;
                TokenKind::Alignment
            }
            b'#' | b'^' | b'_' | b'~' => {
                position += 1;
                TokenKind::Special
            }
            _ => {
                position += text[position..]
                    .chars()
                    .next()
                    .expect("character boundary")
                    .len_utf8();
                while position < text.len() && !b"\\%{}$&#^_~".contains(&text.as_bytes()[position])
                {
                    position += text[position..]
                        .chars()
                        .next()
                        .expect("character boundary")
                        .len_utf8();
                }
                TokenKind::Text
            }
        };
        tokens.push(Token {
            kind,
            span: start..position,
        });
    }
    tokens
}

struct Parser<'a> {
    text: &'a str,
    nodes: Vec<Node>,
    depth: usize,
    definitions: Vec<(&'a str, bool)>,
}

impl<'a> Parser<'a> {
    fn push(&mut self, kind: NodeKind, source: Range<usize>, content: Range<usize>) {
        let text = match kind {
            NodeKind::Protected | NodeKind::Figure => None,
            NodeKind::InlineMath
            | NodeKind::DisplayMath
            | NodeKind::Citation
            | NodeKind::Reference
            | NodeKind::Label
            | NodeKind::Include => Some(self.text[content.clone()].to_owned()),
            _ => literal(&self.text[content.clone()]),
        };
        let editable = text.is_some();
        self.nodes.push(Node {
            id: self.nodes.len(),
            kind,
            source,
            content,
            editable,
            text,
        });
    }

    fn protected(&mut self, span: Range<usize>) {
        self.push(NodeKind::Protected, span.clone(), span);
    }

    fn argument(&self, position: usize, end: usize) -> Option<Range<usize>> {
        group(self.text, spaces(self.text, position, end), b'{', b'}', end)
    }

    fn environment_end(
        &self,
        name: &str,
        mut position: usize,
        limit: usize,
    ) -> Option<(usize, usize)> {
        let mut depth = 1;
        while position < limit {
            match self.text.as_bytes()[position] {
                b'%' => position = comment_end(self.text, position).min(limit),
                b'\\' => {
                    let end = command_end(self.text, position);
                    let command = &self.text[position + 1..end];
                    if matches!(command, "begin" | "end")
                        && let Some(argument) = self.argument(end, limit)
                    {
                        if &self.text[argument.clone()] == name {
                            if command == "begin" {
                                depth += 1;
                            } else {
                                depth -= 1;
                            }
                            if depth == 0 {
                                return Some((position, argument.end + 1));
                            }
                        }
                        position = argument.end + 1;
                    } else {
                        position = end;
                    }
                }
                _ => {
                    position += self.text[position..]
                        .chars()
                        .next()
                        .expect("character boundary")
                        .len_utf8()
                }
            }
        }
        None
    }

    fn region(&mut self, region: Range<usize>, table: bool) {
        if self.depth == 64 {
            self.protected(region);
            return;
        }
        self.depth += 1;
        let mut position = region.start;
        let mut prose_start = position;
        while position < region.end {
            let byte = self.text.as_bytes()[position];
            if !b"\\%${}&".contains(&byte) {
                position += self.text[position..]
                    .chars()
                    .next()
                    .expect("character boundary")
                    .len_utf8();
                continue;
            }
            if byte == b'\\' {
                let end = command_end(self.text, position);
                let name = &self.text[position + 1..end];
                if !self.definitions.contains(&(name, false)) {
                    if matches!(name, "%" | "&" | "_" | "#" | "$" | "{" | "}") {
                        position = end;
                        continue;
                    }
                    if matches!(name, "textbackslash" | "textasciicircum" | "textasciitilde")
                        && self.text[end..region.end].starts_with("{}")
                    {
                        position = end + 2;
                        continue;
                    }
                }
            }
            self.prose(prose_start..position, table);
            let start = position;
            match byte {
                b'%' => {
                    position = comment_end(self.text, position).min(region.end);
                    self.protected(start..position);
                }
                b'{' => {
                    position = group(self.text, position, b'{', b'}', region.end)
                        .map_or(region.end, |argument| argument.end + 1);
                    self.protected(start..position);
                }
                b'$' => {
                    let delimiter = if self.text[position..].starts_with("$$") {
                        "$$"
                    } else {
                        "$"
                    };
                    if let Some(close) =
                        self.math_end(position + delimiter.len(), region.end, delimiter)
                    {
                        position = close + delimiter.len();
                        self.push(
                            if delimiter.len() == 2 {
                                NodeKind::DisplayMath
                            } else {
                                NodeKind::InlineMath
                            },
                            start..position,
                            start + delimiter.len()..close,
                        );
                    } else {
                        position = region.end;
                        self.protected(start..position);
                    }
                }
                b'&' if table => {
                    position += 1;
                }
                b'\\' => {
                    position = self.control(position, region.end, table);
                }
                _ => {
                    position += 1;
                    self.protected(start..position);
                }
            }
            prose_start = position;
        }
        self.prose(prose_start..region.end, table);
        self.depth -= 1;
    }

    fn prose(&mut self, span: Range<usize>, table: bool) {
        let content = trimmed(self.text, span.clone());
        let content = if content.is_empty() {
            span.start..span.start
        } else {
            content
        };
        self.push(
            if table {
                NodeKind::TableCell
            } else {
                NodeKind::Prose
            },
            span,
            content,
        );
    }

    fn list_item_end(&self, mut position: usize, limit: usize) -> usize {
        while position < limit {
            match self.text.as_bytes()[position] {
                b'%' => position = comment_end(self.text, position).min(limit),
                b'{' => {
                    position = group(self.text, position, b'{', b'}', limit)
                        .map_or(limit, |argument| argument.end + 1)
                }
                b'$' => {
                    let delimiter = if self.text[position..].starts_with("$$") {
                        "$$"
                    } else {
                        "$"
                    };
                    position = self
                        .math_end(position + delimiter.len(), limit, delimiter)
                        .map_or(limit, |end| end + delimiter.len());
                }
                b'\\' => {
                    let end = command_end(self.text, position);
                    let name = &self.text[position + 1..end];
                    if matches!(name, "item" | "end") && !self.definitions.contains(&(name, false))
                    {
                        return position;
                    }
                    if name == "begin"
                        && let Some(argument) = self.argument(end, limit)
                    {
                        let environment = &self.text[argument.clone()];
                        position = self
                            .environment_end(environment, argument.end + 1, limit)
                            .map_or(limit, |(_, end)| end);
                    } else if matches!(name, "(" | "[") {
                        let delimiter = if name == "(" { "\\)" } else { "\\]" };
                        position = self
                            .math_end(end, limit, delimiter)
                            .map_or(limit, |end| end + 2);
                    } else {
                        position = self.arguments_end(end, limit);
                    }
                }
                _ => {
                    position += self.text[position..]
                        .chars()
                        .next()
                        .expect("character boundary")
                        .len_utf8()
                }
            }
        }
        limit
    }

    fn math_end(&self, mut position: usize, end: usize, delimiter: &str) -> Option<usize> {
        while position < end {
            if self.text[position..].starts_with(delimiter) {
                return Some(position);
            }
            match self.text.as_bytes()[position] {
                b'\\' => position = command_end(self.text, position),
                b'%' => position = comment_end(self.text, position),
                _ => {
                    position += self.text[position..]
                        .chars()
                        .next()
                        .expect("character boundary")
                        .len_utf8()
                }
            }
        }
        None
    }

    fn control(&mut self, start: usize, limit: usize, table: bool) -> usize {
        let end = command_end(self.text, start);
        let name = &self.text[start + 1..end];
        if matches!(
            name,
            "newcommand"
                | "renewcommand"
                | "providecommand"
                | "DeclareRobustCommand"
                | "newenvironment"
                | "renewenvironment"
        ) {
            let environment = name.ends_with("environment");
            let mut position = spaces(self.text, end, limit);
            if self.text[position..limit].starts_with('*') {
                position = spaces(self.text, position + 1, limit);
            }
            if let Some(target) = self.argument(position, limit) {
                let definition = self.text[target.clone()].trim();
                self.definitions
                    .push((definition.trim_start_matches('\\'), environment));
                position = target.end + 1;
            } else if self.text[position..limit].starts_with('\\') && !environment {
                let finish = command_end(self.text, position);
                self.definitions
                    .push((&self.text[position + 1..finish], false));
                position = finish;
            } else {
                self.protected(start..limit);
                return limit;
            }
            position = self.arguments_end(position, limit);
            self.protected(start..position);
            return position;
        }
        if self.definitions.contains(&(name, false)) {
            let position = self.arguments_end(end, limit);
            self.protected(start..position);
            return position;
        }
        if matches!(
            name,
            "catcode"
                | "makeatletter"
                | "makeatother"
                | "ExplSyntaxOn"
                | "ExplSyntaxOff"
                | "def"
                | "gdef"
                | "edef"
                | "xdef"
                | "let"
        ) {
            self.protected(start..limit);
            return limit;
        }
        if name == "verb" {
            let delimiter_start = if self.text[end..limit].starts_with('*') {
                end + 1
            } else {
                end
            };
            let line_end = self.text[delimiter_start..limit]
                .find(['\r', '\n'])
                .map_or(limit, |offset| delimiter_start + offset);
            let finish =
                self.text[delimiter_start..line_end]
                    .chars()
                    .next()
                    .map_or(line_end, |delimiter| {
                        let body = delimiter_start + delimiter.len_utf8();
                        self.text[body..line_end]
                            .find(delimiter)
                            .map_or(line_end, |offset| body + offset + delimiter.len_utf8())
                    });
            self.protected(start..finish);
            return finish;
        }
        if matches!(name, "(" | "[") {
            let closing = if name == "(" { "\\)" } else { "\\]" };
            if let Some(close) = self.math_end(end, limit, closing) {
                self.push(
                    if name == "(" {
                        NodeKind::InlineMath
                    } else {
                        NodeKind::DisplayMath
                    },
                    start..close + 2,
                    end..close,
                );
                return close + 2;
            }
            self.protected(start..limit);
            return limit;
        }
        if name == "begin" {
            return self.environment(start, end, limit);
        }
        if name == "\\" && table {
            return end;
        }
        if name == "item" {
            let mut position = spaces(self.text, end, limit);
            if let Some(optional) = group(self.text, position, b'[', b']', limit) {
                position = spaces(self.text, optional.end + 1, limit);
            }
            let tail = self.list_item_end(position, limit);
            self.push(
                NodeKind::ListItem,
                start..tail,
                trimmed(self.text, position..tail),
            );
            self.region(position..tail, false);
            return tail;
        }
        let kind = match name {
            "part" | "chapter" | "section" | "subsection" | "subsubsection" | "paragraph"
            | "subparagraph" => Some(NodeKind::Heading),
            "emph" | "textit" => Some(NodeKind::Emphasis),
            "textbf" => Some(NodeKind::Strong),
            "caption" => Some(NodeKind::Caption),
            "cite" | "citep" | "citet" | "autocite" | "parencite" | "textcite" => {
                Some(NodeKind::Citation)
            }
            "ref" | "eqref" | "autoref" | "pageref" => Some(NodeKind::Reference),
            "label" => Some(NodeKind::Label),
            "input" | "include" | "includegraphics" => Some(NodeKind::Include),
            _ => None,
        };
        let mut position = end;
        if position < limit && self.text.as_bytes()[position] == b'*' {
            position += 1;
        }
        loop {
            let optional_start = spaces(self.text, position, limit);
            if let Some(optional) = group(self.text, optional_start, b'[', b']', limit) {
                position = optional.end + 1;
            } else {
                break;
            }
        }
        if let Some(kind) = kind {
            if let Some(argument) = self.argument(position, limit) {
                let finish = argument.end + 1;
                self.push(kind, start..finish, argument.clone());
                if matches!(
                    kind,
                    NodeKind::Heading | NodeKind::Caption | NodeKind::Emphasis | NodeKind::Strong
                ) && literal(&self.text[argument.clone()]).is_none()
                {
                    self.region(argument, false);
                }
                return finish;
            }
            self.protected(start..limit);
            return limit;
        }
        position = self.arguments_end(position, limit);
        self.protected(start..position);
        position
    }

    fn arguments_end(&self, mut position: usize, limit: usize) -> usize {
        loop {
            let argument_start = spaces(self.text, position, limit);
            if let Some(argument) = group(self.text, argument_start, b'{', b'}', limit)
                .or_else(|| group(self.text, argument_start, b'[', b']', limit))
            {
                position = argument.end + 1;
            } else {
                if matches!(self.text.as_bytes().get(argument_start), Some(b'{' | b'[')) {
                    position = limit;
                }
                return position;
            }
        }
    }

    fn environment(&mut self, start: usize, end: usize, limit: usize) -> usize {
        let Some(argument) = self.argument(end, limit) else {
            self.protected(start..limit);
            return limit;
        };
        let name = &self.text[argument.clone()];
        let Some((close, finish)) = self.environment_end(name, argument.end + 1, limit) else {
            self.protected(start..limit);
            return limit;
        };
        if self.definitions.contains(&(name, true)) {
            self.protected(start..finish);
            return finish;
        }
        let mut body = argument.end + 1;
        let optional_start = spaces(self.text, body, close);
        if let Some(optional) = group(self.text, optional_start, b'[', b']', close) {
            body = optional.end + 1;
        }
        match name {
            "document" | "itemize" | "enumerate" | "description" | "table" | "table*"
            | "center" | "quote" | "quotation" | "abstract" => self.region(body..close, false),
            "figure" | "figure*" => {
                self.push(NodeKind::Figure, start..finish, body..close);
                self.region(body..close, false);
            }
            "tabular" | "tabular*" => {
                if let Some(columns) = self.argument(body, close) {
                    self.region(columns.end + 1..close, true);
                } else {
                    self.protected(start..finish);
                }
            }
            "equation" | "equation*" | "displaymath" | "align" | "align*" | "gather"
            | "gather*" => {
                let mut payload = spaces(self.text, body, close);
                while self.text[payload..close].starts_with("\\label") {
                    let command = command_end(self.text, payload);
                    let Some(label) = self.argument(command, close) else {
                        break;
                    };
                    self.push(NodeKind::Label, payload..label.end + 1, label.clone());
                    payload = spaces(self.text, label.end + 1, close);
                }
                self.push(
                    NodeKind::DisplayMath,
                    start..finish,
                    trimmed(self.text, payload..close),
                );
            }
            _ => self.protected(start..finish),
        }
        finish
    }
}
