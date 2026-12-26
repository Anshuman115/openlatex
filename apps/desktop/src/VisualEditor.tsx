import { useEffect, useRef, useState } from 'react';
import { Schema, type Node as PMNode, type NodeSpec } from 'prosemirror-model';
import { EditorState, NodeSelection, TextSelection, type Transaction } from 'prosemirror-state';
import { EditorView, type NodeView } from 'prosemirror-view';
import { keymap } from 'prosemirror-keymap';
import type { DocumentView, NodeKind, SourceNode, SourceRange, VisualEditorProps } from './editor';
import './VisualEditor.css';

const encoder = new TextEncoder();
const decoder = new TextDecoder('utf-8', { ignoreBOM: true });
const literalKind: Partial<Record<NodeKind, true>> = {
  prose: true, heading: true, emphasis: true, strong: true, list_item: true, table_cell: true, caption: true,
};
// Only these trimmed-region kinds collapse to their span start when emptied; rebase depends on that split.
const regionKind: Partial<Record<NodeKind, true>> = { prose: true, table_cell: true };
const fieldLabels: Partial<Record<NodeKind, string>> = {
  inline_math: 'Inline math source',
  display_math: 'Display math source',
  citation: 'Citation keys',
  reference: 'Reference target',
  label: 'Label identifier',
  include: 'Included file path',
};

const block = (tag: string, content: string, extra: Partial<NodeSpec> = {}): NodeSpec => ({
  content, group: 'block', toDOM: () => [tag, 0], ...extra,
});
const schema = new Schema({
  nodes: {
    doc: { content: 'block+' },
    // 'pre' keeps source line breaks when an edit is read back from the DOM; 'normal' would turn them into spaces.
    paragraph: block('p', 'inline*', { whitespace: 'pre' }),
    heading: block('h2', 'inline*', {
      whitespace: 'pre',
      attrs: { level: { default: 2 } },
      toDOM: node => [`h${node.attrs.level}`, 0],
    }),
    bullet_list: block('ul', 'list_item+'),
    ordered_list: block('ol', 'list_item+'),
    list_item: { content: 'block+', toDOM: () => ['li', 0] },
    figure: block('figure', 'block+'),
    caption: block('figcaption', 'inline*', { whitespace: 'pre' }),
    table: block('table', 'table_row+', { toDOM: () => ['table', { class: 'visual-table' }, ['tbody', 0]] }),
    table_row: { content: 'table_cell+', toDOM: () => ['tr', 0] },
    table_cell: { content: 'block+', isolating: true, toDOM: () => ['td', 0] },
    // `prefix` holds blank-line separators; it is not rendered.
    payload: {
      inline: true, group: 'inline', content: 'text*', whitespace: 'pre',
      attrs: { key: {}, kind: {}, prefix: { default: '' } },
      toDOM: node => ['span', { 'data-visual-payload': node.attrs.key, class: `visual-payload visual-${node.attrs.kind}` }, 0],
    },
    // Inert span-edge whitespace: an atom, so the caret cannot enter it and no edit can rewrite it.
    space: {
      inline: true, group: 'inline', atom: true,
      toDOM: () => ['span', { class: 'visual-space', contenteditable: 'false' }, ' '],
    },
    field: {
      inline: true, group: 'inline', atom: true,
      attrs: { key: {}, kind: {}, value: {}, start: {}, end: {} },
      toDOM: node => ['span', { class: 'visual-field' }, `${fieldLabels[node.attrs.kind as NodeKind]}: ${node.attrs.value}`],
    },
    protected: {
      inline: true, group: 'inline', atom: true,
      attrs: { start: {}, end: {}, reason: {}, preview: {} },
      toDOM: node => ['span', { class: 'visual-protected', contenteditable: 'false' }, node.attrs.reason],
    },
    setup: {
      group: 'block', atom: true,
      attrs: { start: {}, end: {}, preview: {} },
      toDOM: () => ['div', { class: 'visual-setup' }, 'Document setup'],
    },
    text: { group: 'inline' },
  },
  marks: {
    emphasis: { toDOM: () => ['em', 0] },
    strong: { toDOM: () => ['strong', 0] },
  },
});

type Entry = { key: string; node: SourceNode };
type Tree = { start: number; end: number; contentStart: number; contentEnd: number; kind: string; entry?: Entry; children: Tree[] };
type Point = { key: string; offset: number };
type Bookmark = { anchor: Point; head: Point };
type Edges = { leading: boolean; trailing: boolean };
type LocalIssue = { message: string; range: SourceRange; retry: boolean };
type FormatKind = 'strong' | 'emphasis';

class SourceText {
  readonly bytes: Uint8Array;
  constructor(source: string) { this.bytes = encoder.encode(source); }
  slice(start: number, end: number) { return decoder.decode(this.bytes.subarray(start, end)); }
}

// Keys are valid for one projection only; a key from another revision must never resolve to a live node id.
const keyedEntries = (document: DocumentView): Entry[] =>
  document.projection.nodes.map(node => ({ key: `r${document.projection.revision}n${node.id}`, node }));

function commandEnd(bytes: Uint8Array, start: number, limit: number) {
  let cursor = start;
  while (cursor < limit && /[A-Za-z]/.test(String.fromCharCode(bytes[cursor]))) cursor++;
  return cursor;
}

function groupEnd(bytes: Uint8Array, start: number, limit: number): number {
  if (bytes[start] !== 123) return start;
  let depth = 1;
  for (let i = start + 1; i < limit; i++) {
    if (bytes[i] === 92) { i++; continue; }
    if (bytes[i] === 123) depth++;
    if (bytes[i] === 125 && --depth === 0) return i + 1;
  }
  return start;
}

function environments(document: DocumentView, source: SourceText) {
  const result: Tree[] = [];
  const stack: { name: string; start: number; body: number }[] = [];
  let setupEnd = 0;
  for (const token of document.projection.tokens) {
    if (token.kind !== 'command') continue;
    const cursor = token.span.start;
    const end = commandEnd(source.bytes, cursor + 1, source.bytes.length);
    const command = source.slice(cursor + 1, end);
    if (command !== 'begin' && command !== 'end') continue;
    let argument = end;
    while (/\s/.test(String.fromCharCode(source.bytes[argument] ?? 0))) argument++;
    const finish = groupEnd(source.bytes, argument, source.bytes.length);
    if (finish === argument) continue;
    const name = source.slice(argument + 1, finish - 1);
    if (command === 'begin') {
      let body = finish;
      if (name === 'tabular' || name === 'tabular*') {
        while (/\s/.test(String.fromCharCode(source.bytes[body] ?? 0))) body++;
        if (source.bytes[body] === 91) {
          while (body < source.bytes.length && source.bytes[body] !== 93) body++;
          body++;
        }
        while (/\s/.test(String.fromCharCode(source.bytes[body] ?? 0))) body++;
        body = groupEnd(source.bytes, body, source.bytes.length) || body;
      }
      if (name === 'document' && setupEnd === 0) setupEnd = finish;
      stack.push({ name, start: cursor, body });
    } else {
      const open = stack.at(-1);
      if (!open || open.name !== name) continue;
      stack.pop();
      const kind = name === 'enumerate' ? 'ordered_list'
        : ['itemize', 'description'].includes(name) ? 'bullet_list'
          : ['tabular', 'tabular*'].includes(name) ? 'table' : '';
      if (kind) result.push({ start: open.start, end: finish, contentStart: open.body, contentEnd: cursor, kind, children: [] });
    }
  }
  return { result, setupEnd };
}

function forest(entries: Entry[], containers: Tree[], setupEnd: number, source: SourceText) {
  const all: Tree[] = [...containers];
  for (const entry of entries) {
    const n = entry.node;
    // Entries wholly inside the preamble go into the setup node. A zero-length body anchor starts exactly at
    // setupEnd, so the test must be start-based; otherwise an empty document has nothing to type into.
    if (setupEnd > 0 && n.source.start < setupEnd && n.source.end <= setupEnd) continue;
    // The closing delimiter of the document environment is structure, not content: the setup node represents it.
    if (setupEnd > 0 && n.kind === 'protected' && source.slice(n.source.start, n.source.end) === '\\end{document}') continue;
    all.push({ start: n.source.start, end: n.source.end, contentStart: n.content.start,
      // A list item's own prose spans the whitespace after its trimmed content, so contain it by the full item.
      contentEnd: n.kind === 'list_item' ? n.source.end : n.content.end, kind: n.kind, entry, children: [] });
  }
  // An empty anchor right before a list item must not come after it, or it would close the item.
  all.sort((a, b) => a.start - b.start || Number(a.end > a.start) - Number(b.end > b.start) || b.end - a.end || Number(!a.entry) - Number(!b.entry));
  const roots: Tree[] = [];
  const stack: Tree[] = [];
  for (const node of all) {
    while (stack.length && !(stack.at(-1)!.contentStart <= node.start && stack.at(-1)!.contentEnd >= node.end)) stack.pop();
    const parent = stack.at(-1);
    if (parent?.entry?.node.editable && literalKind[parent.entry.node.kind] === true) continue;
    if (parent) parent.children.push(node); else roots.push(node);
    if (!node.entry?.node.editable && node.kind !== 'protected') stack.push(node);
    else if (node.kind === 'list_item') stack.push(node);
  }
  return roots;
}

function protectedNode(source: SourceText, start: number, end: number, reason?: string) {
  const preview = source.slice(start, end);
  return schema.nodes.protected.create({ start, end, preview,
    reason: reason ?? (preview.trimStart().startsWith('%') ? 'Comment · preserved' : 'Custom LaTeX · edit in Source'),
  });
}

function headingLevel(raw: string) {
  if (/^\\(?:part|chapter)\b/.test(raw)) return 1;
  if (/^\\subsubsection\b/.test(raw)) return 4;
  if (/^\\subsection\b/.test(raw)) return 3;
  if (/^\\(?:subparagraph|paragraph)\b/.test(raw)) return 5;
  return 2;
}

// Mirrors the Rust escape_literal byte-for-byte; rebase arithmetic depends on it.
function escapeLiteral(text: string) {
  let result = '';
  for (const character of text) {
    if (character === '\\') result += '\\textbackslash{}';
    else if ('{}%&#$_'.includes(character)) result += `\\${character}`;
    else if (character === '^') result += '\\textasciicircum{}';
    else if (character === '~') result += '\\textasciitilde{}';
    else result += character;
  }
  return result;
}

const blank = (text: string) => !/\S/.test(text);

function leadingWhitespaceBytes(text: string) {
  let bytes = 0;
  for (const character of text) {
    if (!/\s/.test(character)) break;
    bytes += encoder.encode(character).length;
  }
  return bytes;
}

const separatorCount = (text: string) => (text.match(/\n\s*\n/g) ?? []).length;

function commandEndString(raw: string, start: number) {
  let end = start + 1;
  while (end < raw.length && /[A-Za-z@]/.test(raw[end])) end += 1;
  if (end === start + 1 && end < raw.length) end += (raw.codePointAt(end) ?? 0) > 0xffff ? 2 : 1;
  return end;
}

// Mirrors Rust literal_offset: UTF-16 units of the decoded literal -> UTF-8 bytes of the raw content.
function literalByteOffset(raw: string, units: number) {
  let bytes = 0;
  let consumed = 0;
  let index = 0;
  while (index < raw.length) {
    if (consumed === units) return bytes;
    let next = index;
    if (raw[index] === '\\') {
      const end = commandEndString(raw, index);
      const command = raw.slice(index + 1, end);
      if (command.length === 1 && '{}%&#$_'.includes(command)) next = end;
      else if ((command === 'textbackslash' || command === 'textasciicircum' || command === 'textasciitilde') && raw.startsWith('{}', end)) next = end + 2;
      else return null;
      consumed += 1;
    } else {
      const code = raw.codePointAt(index) ?? 0;
      next = index + (code > 0xffff ? 2 : 1);
      consumed += next - index;
    }
    bytes += encoder.encode(raw.slice(index, next)).length;
    index = next;
    if (consumed > units) return null;
  }
  return consumed === units ? bytes : null;
}

function documentNode(document: DocumentView, entries: Entry[], drafts: Map<string, string>, keptEmpty: Set<string>) {
  const source = new SourceText(document.source);
  const { result, setupEnd } = environments(document, source);
  const trees = forest(entries, result, setupEnd, source);
  const text = (entry: Entry) => drafts.get(entry.key) ?? entry.node.text ?? '';
  const isBlankRegion = (entry: Entry) => entry.node.editable && regionKind[entry.node.kind] === true && blank(text(entry));
  // Span whitespace outside the editable content stays inert so inline runs keep their separation.
  const leaf = (entry: Entry, value: string, prefix = '', edges: Edges = { leading: true, trailing: true }): PMNode[] => {
    const nodes: PMNode[] = [];
    if (edges.leading) {
      const before = source.slice(entry.node.source.start, entry.node.content.start);
      if (before && blank(before)) nodes.push(schema.nodes.space.create());
    }
    nodes.push(schema.nodes.payload.create(
      { key: entry.key, kind: entry.node.kind, prefix },
      value ? schema.text(value) : undefined,
      entry.node.kind === 'emphasis' ? [schema.marks.emphasis.create()] : entry.node.kind === 'strong' ? [schema.marks.strong.create()] : undefined,
    ));
    if (edges.trailing) {
      const after = source.slice(entry.node.content.end, entry.node.source.end);
      if (after && blank(after)) nodes.push(schema.nodes.space.create());
    }
    return nodes;
  };
  function inline(tree: Tree): PMNode[] {
    const entry = tree.entry;
    if (!entry) return [];
    const n = entry.node;
    if (n.editable && literalKind[n.kind] === true) return leaf(entry, text(entry));
    if (n.editable && fieldLabels[n.kind]) return [schema.nodes.field.create({ key: entry.key, kind: n.kind, value: text(entry), start: n.source.start, end: n.source.end })];
    if (tree.children.length) {
      const contents = inlineChildren(tree.children, tree.contentStart, tree.contentEnd);
      const mark = n.kind === 'strong' ? schema.marks.strong : n.kind === 'emphasis' ? schema.marks.emphasis : null;
      return mark ? contents.map(child => child.mark([...child.marks, mark.create()])) : contents;
    }
    return [protectedNode(source, tree.start, tree.end)];
  }
  function gap(start: number, end: number): PMNode[] {
    if (start >= end) return [];
    const raw = source.slice(start, end);
    // Gap whitespace is layout only; it never becomes document text.
    if (blank(raw)) return [];
    // Known environment delimiters have structural nodes, never editable payloads.
    if (/^(?:\s|\\(?:begin|end)\{(?:document|center|quote|quotation|abstract|table\*?)\})+$/.test(raw)) return [];
    return [protectedNode(source, start, end, 'Source structure · preserved')];
  }
  function inlineChildren(children: Tree[], start: number, end: number) {
    const out: PMNode[] = [];
    let cursor = start;
    for (const child of children) {
      if (child.entry && isBlankRegion(child.entry) && !drafts.has(child.entry.key) && !keptEmpty.has(child.entry.key)) {
        cursor = Math.max(cursor, child.end);
        continue;
      }
      out.push(...gap(cursor, child.start), ...inline(child));
      cursor = Math.max(cursor, child.end);
    }
    out.push(...gap(cursor, end));
    return out;
  }
  function table(tree: Tree) {
    const delimiters = document.projection.tokens.filter(token => token.span.start >= tree.contentStart && token.span.end <= tree.contentEnd
      && ((token.kind === 'alignment' && source.slice(token.span.start, token.span.end) === '&')
        || (token.kind === 'command' && source.slice(token.span.start, token.span.end) === '\\\\')));
    const rows: PMNode[] = [];
    let cells: PMNode[] = [];
    let start = tree.contentStart;
    const addCell = (end: number) => {
      const children = tree.children.filter(child => child.start >= start && child.end <= end);
      cells.push(schema.nodes.table_cell.create(null, flow(children, start, end)));
    };
    for (const token of delimiters) {
      addCell(token.span.start);
      start = token.span.end;
      if (source.slice(token.span.start, token.span.end) === '\\\\') {
        rows.push(schema.nodes.table_row.create(null, cells));
        cells = [];
      }
    }
    const remainder = tree.children.some(child => child.end > start && (child.entry?.node.text?.length || (child.kind !== 'table_cell' && child.kind !== 'prose')));
    if (remainder || source.slice(start, tree.contentEnd).trim() || cells.length) addCell(tree.contentEnd);
    if (cells.length) rows.push(schema.nodes.table_row.create(null, cells));
    return schema.nodes.table.create(null, rows.length ? rows : [schema.nodes.table_row.create(null, schema.nodes.table_cell.create(null, schema.nodes.paragraph.create()))]);
  }
  function flow(children: Tree[], start: number, end: number): PMNode[] {
    const output: PMNode[] = [];
    let pending: PMNode[] = [];
    let cursor = start;
    const flush = () => { if (pending.length) { output.push(schema.nodes.paragraph.create(null, pending)); pending = []; } };
    const addGap = (from: number, to: number) => {
      if (from >= to) return;
      const raw = source.slice(from, to);
      if (blank(raw)) { if (/\n\s*\n/.test(raw)) flush(); return; }
      pending.push(...gap(from, to));
    };
    const pushLiteral = (entry: Entry) => {
      const value = text(entry);
      if (!value.includes('\n\n')) { pending.push(...leaf(entry, value)); return; }
      const parts: { value: string; prefix: string }[] = [];
      const pieces = value.split(/(\n\s*\n)/);
      let prefix = '';
      for (let index = 0; index < pieces.length; index++) {
        if (index % 2 === 1) { prefix = pieces[index]; continue; }
        parts.push({ value: pieces[index], prefix });
        prefix = '';
      }
      parts.forEach((part, index) => {
        if (index > 0) flush();
        pending.push(...leaf(entry, part.value, part.prefix, { leading: index === 0, trailing: index === parts.length - 1 }));
      });
    };
    for (const tree of children) {
      addGap(cursor, tree.start);
      cursor = Math.max(cursor, tree.end);
      const entry = tree.entry;
      // Blank region anchors are source-only and must not paint empty paragraphs; they materialise only for an
      // open draft or when the flow has nothing else.
      if (entry && isBlankRegion(entry)) {
        if (drafts.has(entry.key) || keptEmpty.has(entry.key)) { flush(); pending.push(...leaf(entry, text(entry))); flush(); }
        continue;
      }
      if (tree.kind === 'table') { flush(); output.push(table(tree)); continue; }
      if (tree.kind === 'bullet_list' || tree.kind === 'ordered_list') {
        flush();
        const items: PMNode[] = [];
        let prefix: Tree[] = [];
        const flushPrefix = () => {
          if (!prefix.length) return;
          const relevant = prefix.filter(child => !(child.entry && isBlankRegion(child.entry)));
          if (relevant.length) items.push(schema.nodes.list_item.create(null, flow(relevant, relevant[0].start, relevant.at(-1)!.end)));
          prefix = [];
        };
        for (const child of tree.children) {
          if (child.kind === 'list_item') {
            flushPrefix();
            const content = child.entry?.node.editable ? [schema.nodes.paragraph.create(null, inline(child))] : flow(child.children, child.contentStart, child.contentEnd);
            items.push(schema.nodes.list_item.create(null, content));
          } else prefix.push(child);
        }
        flushPrefix();
        if (items.length) output.push(schema.nodes[tree.kind].create(null, items));
        continue;
      }
      if (tree.kind === 'figure') {
        flush();
        output.push(schema.nodes.figure.create(null, flow(tree.children, tree.contentStart, tree.contentEnd)));
        continue;
      }
      if (tree.kind === 'heading' || tree.kind === 'caption' || tree.kind === 'display_math') {
        flush();
        output.push(tree.kind === 'display_math' ? schema.nodes.paragraph.create(null, inline(tree))
          : schema.nodes[tree.kind].create(tree.kind === 'heading' ? { level: headingLevel(source.slice(tree.start, tree.contentStart)) } : null, inline(tree)));
        continue;
      }
      // A container we have no structural node for: keep its children, never drop them.
      if (!entry) { flush(); output.push(...flow(tree.children, tree.contentStart, tree.contentEnd)); continue; }
      if (entry.node.editable && literalKind[entry.node.kind] === true) pushLiteral(entry);
      else pending.push(...inline(tree));
    }
    addGap(cursor, end);
    flush();
    if (!output.length) {
      const anchor = children.find(child => child.entry && isBlankRegion(child.entry))?.entry;
      return [schema.nodes.paragraph.create(null, anchor ? leaf(anchor, text(anchor)) : undefined)];
    }
    return output;
  }
  const content = flow(trees, setupEnd, source.bytes.length);
  if (setupEnd) content.unshift(schema.nodes.setup.create({ start: 0, end: setupEnd, preview: source.slice(0, setupEnd) }));
  return schema.nodes.doc.create(null, content);
}

function payloads(doc: PMNode) {
  const values = new Map<string, string>();
  doc.descendants(node => {
    if (node.type.name === 'payload') values.set(node.attrs.key as string, (values.get(node.attrs.key as string) ?? '') + node.attrs.prefix + node.textContent);
    if (node.type.name === 'field') values.set(node.attrs.key as string, node.attrs.value);
  });
  return values;
}

function pointAt(doc: PMNode, position: number): Point | null {
  let found: Point | null = null;
  const offsets = new Map<string, number>();
  doc.descendants((node, pos) => {
    if (node.type.name !== 'payload') return;
    const key = node.attrs.key as string;
    const start = (offsets.get(key) ?? 0) + (node.attrs.prefix as string).length;
    if (position >= pos && position <= pos + node.nodeSize) found = { key, offset: start + Math.max(0, Math.min(node.textContent.length, position - pos - 1)) };
    offsets.set(key, start + node.textContent.length);
  });
  return found;
}

const payloadPositions = new WeakMap<PMNode, Map<string, { position: number; from: number; length: number }[]>>();

// A payload's decoded offset includes every earlier occurrence of the same node, so offsets accumulate across the
// whole document rather than within the containing block.
function payloadOccurrences(doc: PMNode) {
  const cached = payloadPositions.get(doc);
  if (cached) return cached;
  const totals = new Map<string, number>();
  const index = new Map<string, { position: number; from: number; length: number }[]>();
  doc.descendants((node, position) => {
    if (node.type.name !== 'payload') return;
    const key = node.attrs.key as string;
    const from = (totals.get(key) ?? 0) + (node.attrs.prefix as string).length;
    const length = node.textContent.length;
    const occurrence = { position, from, length };
    const list = index.get(key);
    if (list) list.push(occurrence); else index.set(key, [occurrence]);
    totals.set(key, from + length);
  });
  payloadPositions.set(doc, index);
  return index;
}

function blockPayloads(doc: PMNode, position: number) {
  const resolved = doc.resolve(position);
  for (let depth = resolved.depth; depth > 0; depth -= 1) {
    const node = resolved.node(depth);
    if (!node.isTextblock) continue;
    const base = resolved.start(depth);
    const index = payloadOccurrences(doc);
    const list: { key: string; position: number; from: number; length: number }[] = [];
    node.descendants((child, offset) => {
      if (child.type.name !== 'payload') return;
      const key = child.attrs.key as string;
      const found = index.get(key)?.find(entry => entry.position === base + offset);
      if (found) list.push({ key, ...found });
    });
    return list;
  }
  return [];
}

// Caret positions outside payloads (inert space, atom edges) snap to the nearest payload in the same textblock.
function snapPoint(doc: PMNode, position: number): Point | null {
  const list = blockPayloads(doc, position);
  let best: Point | null = null;
  let distance = Infinity;
  for (const item of list) {
    const inner = item.position + 1;
    const clamped = Math.max(inner, Math.min(inner + item.length, position));
    const gap = Math.abs(clamped - position);
    if (gap < distance) { distance = gap; best = { key: item.key, offset: item.from + (clamped - inner) }; }
  }
  return best;
}

function resolvePoint(doc: PMNode, position: number): Point | null {
  return pointAt(doc, position) ?? snapPoint(doc, position);
}

function positionAt(doc: PMNode, point: Point) {
  let result: number | null = null;
  let total = 0;
  doc.descendants((node, pos) => {
    if (node.type.name !== 'payload' || node.attrs.key !== point.key) return;
    total += (node.attrs.prefix as string).length;
    if (result === null && point.offset <= total + node.textContent.length) result = pos + 1 + Math.max(0, point.offset - total);
    total += node.textContent.length;
  });
  return result;
}

function bookmark(state: EditorState): Bookmark | null {
  const anchor = resolvePoint(state.doc, state.selection.anchor);
  const head = resolvePoint(state.doc, state.selection.head);
  return anchor && head ? { anchor, head } : null;
}

// Payload text is allowed to change; everything else (types, attributes, inert text, atoms) must not.
function structure(node: PMNode) {
  let output = '';
  const walk = (current: PMNode) => {
    if (current.isText) { output += `text:${current.text};`; return; }
    if (current.type.name === 'payload') { output += `payload:${current.attrs.key}:${current.attrs.kind}:${current.attrs.prefix};`; return; }
    output += `${current.type.name}:${JSON.stringify(current.attrs, (key, value) => key === 'preview' ? undefined : value)}[`;
    current.forEach(child => walk(child));
    output += '];';
  };
  walk(node);
  return output;
}

function codePointBefore(value: string, offset: number) {
  if (offset < 1) return 0;
  const low = value.charCodeAt(offset - 1);
  return offset >= 2 && low >= 0xdc00 && low <= 0xdfff && value.charCodeAt(offset - 2) >= 0xd800 && value.charCodeAt(offset - 2) <= 0xdbff ? 2 : 1;
}

function codePointAfter(value: string, offset: number) {
  const high = value.charCodeAt(offset);
  return high >= 0xd800 && high <= 0xdbff && value.charCodeAt(offset + 1) >= 0xdc00 && value.charCodeAt(offset + 1) <= 0xdfff ? 2 : 1;
}

// Node ids are positional, so they are only reused when the returned projection has exactly one node with the
// same kind, the same decoded text and the position this edit implies. The verbatim span is checked first.
function rebase(baseSource: string, entries: Entry[], returned: DocumentView, sent: Map<string, string>) {
  const previous = new SourceText(baseSource);
  const incoming = new SourceText(returned.source);
  const patches = entries.filter(entry => sent.has(entry.key)).sort((a, b) => a.node.content.start - b.node.content.start);
  const mapped = new Map<number, Entry>();
  const used = new Set<number>();
  for (const entry of entries) {
    let delta = 0;
    for (const patch of patches) {
      if (patch.key === entry.key) break;
      if (patch.node.content.end > entry.node.content.start) continue;
      const replacement = sent.get(patch.key)!;
      const encoded = encoder.encode(literalKind[patch.node.kind] === true ? escapeLiteral(replacement) : replacement).length;
      delta += encoded - (patch.node.content.end - patch.node.content.start);
    }
    const replacement = sent.get(entry.key);
    const literal = literalKind[entry.node.kind] === true;
    const text = replacement ?? entry.node.text;
    let matched: SourceNode | null = null;
    if (replacement !== undefined) {
      const escaped = literal ? escapeLiteral(replacement) : replacement;
      // A content-only rewrite leaves the verbatim span as prefix + replacement + suffix, unless the
      // whitespace-only span merges into a neighbour's. Verify the returned bytes instead of trusting the model.
      const expected = `${previous.slice(entry.node.source.start, entry.node.content.start)}${escaped}${previous.slice(entry.node.content.end, entry.node.source.end)}`;
      const spanStart = entry.node.source.start + delta;
      const exact = returned.projection.nodes.filter(node => !used.has(node.id) && node.editable === entry.node.editable
        && node.kind === entry.node.kind && node.text === text && node.source.start === spanStart
        && incoming.slice(node.source.start, node.source.end) === expected);
      if (exact.length === 1) matched = exact[0];
    }
    if (!matched) {
      const base = entry.node.content.start + delta;
      const candidates: number[] = [];
      if (replacement === undefined) candidates.push(base);
      else {
        const escaped = literal ? escapeLiteral(replacement) : replacement;
        if (literal && blank(escaped)) {
          // An emptied trimmed region collapses to the start of its whitespace span.
          if (entry.node.kind === 'prose' || entry.node.kind === 'table_cell') candidates.push(entry.node.source.start + delta);
          candidates.push(base);
        } else {
          // Trimmed regions move past leading whitespace; only an equation-style environment trims math payloads.
          const trimmedMath = entry.node.kind === 'display_math'
            && previous.slice(entry.node.source.start, entry.node.source.end).startsWith('\\begin{');
          if (literal || trimmedMath) candidates.push(base + leadingWhitespaceBytes(escaped));
          candidates.push(base);
        }
      }
      for (const start of new Set(candidates)) {
        const matches = returned.projection.nodes.filter(node => !used.has(node.id) && node.editable === entry.node.editable
          && node.kind === entry.node.kind && node.content.start === start && node.text === text);
        if (matches.length) { if (matches.length === 1) matched = matches[0]; break; }
      }
    }
    if (matched) { mapped.set(matched.id, entry); used.add(matched.id); }
  }
  return returned.projection.nodes.map(node => ({ key: mapped.get(node.id)?.key ?? `r${returned.projection.revision}n${node.id}`, node }));
}

type EditorController = { retry(): void; source(): void; format(kind: FormatKind): void };

export function VisualEditor(props: VisualEditorProps) {
  const host = useRef<HTMLDivElement>(null);
  const controller = useRef<EditorController | null>(null);
  const latest = useRef(props);
  latest.current = props;
  const [issue, setIssue] = useState<LocalIssue | null>(null);
  const [pending, setPending] = useState(false);
  const [retained, setRetained] = useState('');
  const refresh = useRef<(document: DocumentView) => void>(() => {});
  const syncReadOnly = useRef<() => void>(() => {});

  useEffect(() => {
    const mount = host.current;
    if (!mount) return;
    let alive = true;
    let base = latest.current.document;
    let entries: Entry[] = keyedEntries(base);
    const drafts = new Map<string, string>();
    const fieldDrafts = new Map<string, string>();
    // Session-local emptied region anchors that must stay visible so the caret still has a paragraph.
    const keptEmpty = new Set<string>();
    const fieldViews = new Set<(readOnly: boolean) => void>();
    let sending = false;
    let blocked = false;
    let timer: number | undefined;
    let sequence = 0;
    let group = '';
    let groupTime = 0;
    let deferred: DocumentView | null = null;
    const instance = globalThis.crypto.randomUUID();
    const entryFor = (key: string) => entries.find(entry => entry.key === key);
    const newGroup = () => { group = ''; groupTime = 0; };
    const actionGroup = () => {
      const now = Date.now();
      if (!group || now - groupTime > 900) group = `visual:${instance}:${++sequence}`;
      groupTime = now;
      return group;
    };
    const rangeForSelection = () => {
      const from = resolvePoint(view.state.doc, view.state.selection.from);
      const to = resolvePoint(view.state.doc, view.state.selection.to);
      const first = from && entryFor(from.key);
      const last = to && entryFor(to.key);
      if (first && last) {
        return { start: Math.min(first.node.source.start, last.node.source.start), end: Math.max(first.node.source.end, last.node.source.end) };
      }
      return { start: 0, end: encoder.encode(base.source).length };
    };
    const showIssue = (message: string, options: { range?: SourceRange; retry?: boolean } = {}) => {
      if (!alive) return;
      setIssue({ message, range: options.range ?? rangeForSelection(), retry: options.retry ?? false });
      setRetained([...drafts.values(), ...fieldDrafts.values()].join('\n\n'));
    };
    const pruneKeptEmpty = () => {
      for (const key of [...keptEmpty]) {
        const node = entryFor(key)?.node;
        if (!node || regionKind[node.kind] !== true || !blank(node.text ?? '')) keptEmpty.delete(key);
      }
    };
    // Our own rebuilds replace the whole document; dispatching (rather than swapping the state) keeps
    // ProseMirror's DOM observer in step with it.
    const applyDocument = (doc: PMNode, saved: Bookmark | null) => {
      const transaction = view.state.tr.replaceWith(0, view.state.doc.content.size, doc.content).setMeta('visualRebuild', true);
      if (!transaction.docChanged) return;
      if (saved) {
        const anchor = positionAt(transaction.doc, saved.anchor);
        const head = positionAt(transaction.doc, saved.head);
        if (anchor !== null && head !== null) transaction.setSelection(TextSelection.create(transaction.doc, anchor, head));
      }
      view.dispatch(transaction);
    };
    const rebuild = (saved: Bookmark | null = bookmark(view.state)) => applyDocument(documentNode(base, entries, drafts, keptEmpty), saved);
    const remember = (doc: PMNode) => {
      for (const [key, value] of payloads(doc)) {
        const entry = entryFor(key);
        if (!entry?.node.editable) continue;
        if (value === entry.node.text) drafts.delete(key); else drafts.set(key, value);
      }
      setPending(drafts.size > 0 || sending);
    };
    const schedule = () => {
      clearTimeout(timer);
      if (!blocked) timer = window.setTimeout(() => { void flush(); }, 160);
    };
    const rememberEmpty = (batch: Map<string, string>, caret: Bookmark | null) => {
      for (const key of batch.keys()) {
        const node = entryFor(key)?.node;
        if (!node || regionKind[node.kind] !== true) continue;
        // Only the paragraph the caret lives in must survive being emptied; the rest collapse with the source.
        if (blank(node.text ?? '') && (caret?.anchor.key === key || caret?.head.key === key)) keptEmpty.add(key);
        else keptEmpty.delete(key);
      }
      pruneKeptEmpty();
    };
    // Verified re-keying against a newer projection: a draft survives only when the exact source span it came
    // from still parses to the same node. Ids are never guessed across revisions.
    const resyncKeys = (next: DocumentView): Entry[] | null => {
      if (next.fileId !== base.fileId) return drafts.size || fieldDrafts.size ? null : keyedEntries(next);
      for (const [key] of [...drafts]) {
        const entry = entryFor(key);
        if (entry && regionKind[entry.node.kind] === true && blank(escapeLiteral(drafts.get(key)!))) {
          drafts.delete(key);
          keptEmpty.add(key);
        }
      }
      const previous = new SourceText(base.source);
      const incoming = new SourceText(next.source);
      const index = new Map<string, SourceNode[]>();
      for (const node of next.projection.nodes) {
        const signature = `${node.kind}\u0000${node.editable}\u0000${incoming.slice(node.source.start, node.source.end)}`;
        const bucket = index.get(signature);
        if (bucket) bucket.push(node); else index.set(signature, [node]);
      }
      const keys = new Map<number, string>();
      const claimed = new Set<number>();
      const preserved = new Set<string>();
      for (const entry of entries) {
        const signature = `${entry.node.kind}\u0000${entry.node.editable}\u0000${previous.slice(entry.node.source.start, entry.node.source.end)}`;
        const matches = index.get(signature)?.filter(node => !claimed.has(node.id) && node.text === entry.node.text) ?? [];
        if (matches.length !== 1) continue;
        keys.set(matches[0].id, entry.key);
        claimed.add(matches[0].id);
        preserved.add(entry.key);
      }
      for (const key of new Set([...drafts.keys(), ...fieldDrafts.keys()])) if (!preserved.has(key)) return null;
      return next.projection.nodes.map(node => ({ key: keys.get(node.id) ?? `r${next.projection.revision}n${node.id}`, node }));
    };
    const adopt = (next: DocumentView): boolean => {
      const keyed = resyncKeys(next);
      if (!keyed) {
        blocked = true;
        showIssue('The source changed while a Visual draft was open. The draft is retained; copy it, then resolve the exact region in Source.');
        return false;
      }
      const saved = bookmark(view.state);
      base = next;
      entries = keyed;
      pruneKeptEmpty();
      newGroup();
      blocked = false;
      rebuild(saved);
      setIssue(null);
      return true;
    };
    const sync = () => {
      const next = latest.current.document;
      if (next.fileId === base.fileId && next.projection.revision === base.projection.revision) return true;
      return adopt(next);
    };
    // True when every rendered payload already matches the accepted projection, so an accepted batch needs no
    // document rebuild at all and the caret can stay untouched. Protected nodes and the setup segment hold source
    // ranges that shift with the text, so their presence always forces a rebuild.
    const domIsCurrent = () => {
      if (drafts.size || fieldDrafts.size) return false;
      let current = true;
      view.state.doc.descendants(node => {
        if (!current) return;
        if (node.type.name === 'protected' || node.type.name === 'setup') { current = false; return; }
        if (node.type.name !== 'payload' && node.type.name !== 'field') return;
        const entry = entryFor(node.attrs.key as string);
        if (!entry) { current = false; return; }
        if (node.type.name === 'payload') {
          if (node.textContent !== (entry.node.text ?? '')) current = false;
          return;
        }
        if (node.attrs.value !== (entry.node.text ?? '')
          || node.attrs.start !== entry.node.source.start || node.attrs.end !== entry.node.source.end) current = false;
      });
      return current;
    };
    async function flush(): Promise<boolean> {
      if (sending || blocked || !drafts.size) return !sending && !blocked;
      // Replacing the document mid-composition tears down the IME session; compositionend reschedules.
      if (view.composing) return false;
      if (!sync()) return false;
      const batch = new Map(drafts);
      const targets = [...batch].map(([key, replacement]) => ({ nodeId: entryFor(key)?.node.id, replacement }));
      if (targets.some(target => target.nodeId === undefined)) {
        blocked = true;
        showIssue('This draft no longer has an exact source target. Copy the retained text and resolve it in Source.', { retry: true });
        return false;
      }
      sending = true;
      setPending(true);
      try {
        const returned = await latest.current.onChange(targets.map(target => ({ nodeId: target.nodeId!, replacement: target.replacement })), actionGroup());
        if (!alive) return false;
        const saved = bookmark(view.state);
        const nextEntries = rebase(base.source, entries, returned, batch);
        base = returned;
        entries = nextEntries;
        for (const [key, value] of batch) {
          if (drafts.get(key) === value) drafts.delete(key);
          if (fieldDrafts.get(key) === value) fieldDrafts.delete(key);
        }
        rememberEmpty(batch, saved);
        if ([...drafts.keys()].some(key => !entryFor(key))) {
          blocked = true;
          showIssue('The accepted edit changed this source structure. Your unsaved draft is retained; copy it before resolving the exact region in Source.', { retry: true });
        } else if (domIsCurrent()) {
          setIssue(null);
        } else {
          rebuild(saved);
          setIssue(null);
        }
        return !blocked;
      } catch (error) {
        if (alive) {
          const next = latest.current.document;
          if (next.fileId !== base.fileId || next.projection.revision !== base.projection.revision) deferred = next;
          blocked = true;
          showIssue(`${error instanceof Error ? error.message : String(error)} Your draft is retained. Retry, or edit the exact region in Source.`, { retry: true });
        }
        return false;
      } finally {
        sending = false;
        if (alive) {
          setPending(drafts.size > 0);
          if (!blocked && drafts.size) schedule();
          else if (deferred) {
            const next = deferred;
            deferred = null;
            adopt(next);
          }
        }
      }
    }
    function replaceSelection(value: string, from = view.state.selection.from, to = view.state.selection.to) {
      if (latest.current.readOnly) return true;
      const doc = view.state.doc;
      const start = resolvePoint(doc, from);
      const finish = resolvePoint(doc, to);
      if (!start || !finish) { showIssue('Choose editable text, or open this construct in Source.'); return true; }
      const keys: string[] = [];
      let unsafe = false;
      doc.nodesBetween(from, to, node => {
        if (node.type.name === 'field' || node.type.name === 'protected' || node.type.name === 'setup') unsafe = true;
        if (node.type.name === 'payload' && !keys.includes(node.attrs.key as string)) keys.push(node.attrs.key as string);
      });
      if (!keys.includes(start.key)) keys.unshift(start.key);
      if (!keys.includes(finish.key)) keys.push(finish.key);
      const values = payloads(doc);
      // In place: one payload occurrence and no paragraph separator moved, so the DOM edit is the whole edit.
      if (start.key === finish.key && !unsafe && start.offset <= finish.offset) {
        const current = values.get(start.key) ?? '';
        const occurrence = blockPayloads(doc, from).find(item => item.key === start.key
          && start.offset >= item.from && finish.offset <= item.from + item.length);
        const next = current.slice(0, start.offset) + value + current.slice(finish.offset);
        if (occurrence && separatorCount(next) === separatorCount(current)) {
          const inner = occurrence.position + 1;
          const tail = inner + occurrence.length;
          const leadCaret = from === to && from === occurrence.position;
          const pmFrom = leadCaret ? inner : Math.max(from, inner);
          const pmTo = leadCaret ? inner : Math.min(to, tail);
          if ((leadCaret || (from >= inner && to <= tail)) && pmTo >= pmFrom) {
            view.dispatch(view.state.tr.insertText(value, pmFrom, pmTo).setMeta('visualDraft', true));
            return true;
          }
        }
      }
      const first = entryFor(start.key);
      const last = entryFor(finish.key);
      const crossing = start.key !== finish.key;
      if (!first || !last || unsafe || start.offset > finish.offset) {
        showIssue('This selection crosses protected content. Narrow it to text, or make the change in Source.');
        return true;
      }
      if (crossing) {
        // Only top-level prose paragraphs merge: no heading, list, table, field or protected content may be
        // re-parented, and nothing between them is dropped.
        const parentOf = (position: number) => {
          const resolved = doc.resolve(position);
          for (let depth = resolved.depth; depth > 0; depth -= 1) {
            if (resolved.node(depth).isTextblock) return depth === 1 ? 'doc' : resolved.node(depth - 1).type.name;
          }
          return '';
        };
        let allowed = parentOf(from) === 'doc' && parentOf(to) === 'doc';
        doc.nodesBetween(from, to, node => {
          if (node.type.name === 'payload') {
            const entry = entryFor(node.attrs.key as string);
            if (!entry || entry.node.kind !== 'prose') allowed = false;
          } else if (node.isBlock && node.type.name !== 'paragraph') allowed = false;
        });
        if (!allowed) {
          showIssue('This selection crosses a heading, list, table, equation, field or protected content. Select a smaller range, or make the change in Source.');
          return true;
        }
        const head = values.get(start.key) ?? '';
        const tail = values.get(finish.key) ?? '';
        drafts.set(start.key, head.slice(0, start.offset) + value + tail.slice(finish.offset));
        for (const key of keys) if (key !== start.key) drafts.set(key, '');
      } else {
        const current = values.get(start.key) ?? '';
        drafts.set(start.key, current.slice(0, start.offset) + value + current.slice(finish.offset));
      }
      rebuild({ anchor: { key: start.key, offset: start.offset + value.length }, head: { key: start.key, offset: start.offset + value.length } });
      remember(view.state.doc);
      schedule();
      return true;
    }
    const deleteDecoded = (key: string, fromOffset: number, toOffset: number) => {
      const doc = view.state.doc;
      const pmFrom = positionAt(doc, { key, offset: fromOffset });
      const pmTo = positionAt(doc, { key, offset: toOffset });
      if (pmFrom === null || pmTo === null || pmTo <= pmFrom) return false;
      if (!blockPayloads(doc, pmFrom).some(entry => entry.key === key
        && fromOffset >= entry.from && toOffset <= entry.from + entry.length)) return false;
      view.dispatch(view.state.tr.insertText('', pmFrom, pmTo).setMeta('visualDraft', true));
      return true;
    };
    const deleteText = (backward: boolean) => {
      if (latest.current.readOnly) return true;
      const doc = view.state.doc;
      if (!view.state.selection.empty) return replaceSelection('');
      const position = view.state.selection.from;
      const point = resolvePoint(doc, position);
      if (!point) return true;
      const values = payloads(doc);
      const value = values.get(point.key) ?? '';
      if (backward ? point.offset > 0 : point.offset < value.length) {
        const step = backward ? codePointBefore(value, point.offset) : codePointAfter(value, point.offset);
        const from = backward ? point.offset - step : point.offset;
        if (deleteDecoded(point.key, from, from + step)) return true;
        const target = positionAt(doc, { key: point.key, offset: backward ? point.offset - step : point.offset + step });
        if (target === null) return true;
        return replaceSelection('', Math.min(position, target), Math.max(position, target));
      }
      const resolved = doc.resolve(position);
      const textblock = (() => {
        for (let depth = resolved.depth; depth > 0; depth -= 1) {
          if (resolved.node(depth).isTextblock) return { start: resolved.start(depth), end: resolved.end(depth) };
        }
        return null;
      })();
      const list = blockPayloads(doc, position);
      if (textblock) {
        const firstItem = list[0];
        const lastItem = list.at(-1);
        // Only the paragraph's own first/last payload (allowing one inert edge space) may join the boundary;
        // anything else in between means the boundary is not what Backspace/Delete targets.
        const atStart = backward && point.offset === 0 && !!firstItem && firstItem.key === point.key
          && position <= firstItem.position + 1 && firstItem.position <= textblock.start + 1;
        const atEnd = !backward && point.offset === value.length && !!lastItem && lastItem.key === point.key
          && position >= lastItem.position + 1 + lastItem.length
          && lastItem.position + 1 + lastItem.length >= textblock.end - 1;
        // At a paragraph edge the boundary itself is removed, which joins the two prose paragraphs.
        if (atStart) {
          if (entryFor(point.key)?.node.kind === 'prose' && textblock.start > 1) {
            const previous = resolvePoint(doc, textblock.start - 1);
            if (previous) {
              const entry = entryFor(previous.key);
              if (previous.key === point.key || entry?.node.kind === 'prose') return replaceSelection('', textblock.start - 1, textblock.start);
            }
          }
          return true;
        }
        if (atEnd) {
          if (entryFor(point.key)?.node.kind === 'prose' && textblock.end + 1 <= doc.content.size) {
            const next = resolvePoint(doc, textblock.end + 1);
            if (next) {
              const entry = entryFor(next.key);
              if (next.key === point.key || entry?.node.kind === 'prose') return replaceSelection('', textblock.end, textblock.end + 1);
            }
          }
          return true;
        }
      }
      const candidates = (backward
        ? list.filter(item => item.position + 1 + item.length <= position)
        : list.filter(item => item.position + 1 >= position)).filter(item => item.key !== point.key);
      const near = backward ? candidates.at(-1) : candidates[0];
      if (!near) return true;
      const nearValue = values.get(near.key) ?? '';
      if (!nearValue.length) return true;
      if (backward) {
        const step = codePointBefore(nearValue, nearValue.length);
        deleteDecoded(near.key, near.from + nearValue.length - step, near.from + nearValue.length);
        return true;
      }
      const step = codePointAfter(nearValue, 0);
      deleteDecoded(near.key, near.from, near.from + step);
      return true;
    };
    const enter = () => {
      if (latest.current.readOnly) return true;
      const point = pointAt(view.state.doc, view.state.selection.from) ?? resolvePoint(view.state.doc, view.state.selection.from);
      const entry = point && entryFor(point.key);
      if (entry?.node.kind === 'table_cell') {
        let next: number | null = null;
        view.state.doc.descendants((node, pos) => {
          if (next === null && node.type.name === 'payload' && node.attrs.kind === 'table_cell' && pos > view.state.selection.from) next = pos + 1;
        });
        if (next !== null) { view.dispatch(view.state.tr.setSelection(TextSelection.create(view.state.doc, next))); return true; }
        showIssue('This is the last table cell. Add rows or columns in Source.');
        return true;
      }
      if (entry && (entry.node.kind === 'prose' || entry.node.kind === 'list_item')) return replaceSelection('\n\n');
      showIssue('Use the field for math and references, or edit this structure in Source.');
      return true;
    };
    const sourceFor = (node: PMNode) => latest.current.onSource({ start: node.attrs.start, end: node.attrs.end });
    function protectedView(node: PMNode): NodeView {
      const dom = window.document.createElement(node.type.name === 'setup' ? 'div' : 'span');
      dom.className = node.type.name === 'setup' ? 'visual-setup' : 'visual-protected';
      dom.contentEditable = 'false';
      const details = window.document.createElement('details');
      const summary = window.document.createElement('summary');
      summary.textContent = node.type.name === 'setup' ? 'Document setup · preserved' : node.attrs.reason;
      const explanation = window.document.createElement('p');
      explanation.textContent = 'Kept exactly as written. Edit this region in Source; other text remains editable here.';
      const pre = window.document.createElement('pre');
      pre.textContent = node.attrs.preview;
      const open = window.document.createElement('button');
      open.type = 'button'; open.textContent = 'Edit exact source'; open.onclick = () => sourceFor(node);
      details.append(summary, explanation, pre, open); dom.append(details);
      return { dom, stopEvent: () => true, ignoreMutation: () => true };
    }
    function fieldView(initial: PMNode, _view: EditorView, getPos: () => number | undefined): NodeView {
      let node = initial;
      const dom = window.document.createElement('span');
      dom.className = `visual-field visual-field-${node.attrs.kind}`;
      dom.contentEditable = 'false';
      const details = window.document.createElement('details');
      const summary = window.document.createElement('summary');
      const label = window.document.createElement('label');
      const input = window.document.createElement('textarea');
      input.rows = node.attrs.kind === 'display_math' ? 3 : 1;
      input.value = fieldDrafts.get(node.attrs.key) ?? node.attrs.value;
      input.setAttribute('aria-label', fieldLabels[node.attrs.kind as NodeKind] ?? 'Source value');
      label.append(window.document.createTextNode(fieldLabels[node.attrs.kind as NodeKind] ?? 'Source value'), input);
      const help = window.document.createElement('small');
      help.textContent = node.attrs.kind.includes('math') ? 'LaTeX math, without delimiters. Typeset result appears in the PDF.'
        : node.attrs.kind === 'citation' ? 'Bibliography keys, separated by commas.'
          : node.attrs.kind === 'include' ? 'Project-relative path. The file is not an image preview.' : 'Exact LaTeX identifier, not display text.';
      const apply = window.document.createElement('button');
      apply.type = 'button'; apply.textContent = 'Apply';
      const open = window.document.createElement('button');
      open.type = 'button'; open.textContent = 'Source'; open.onclick = () => sourceFor(node);
      const updateSummary = () => { summary.textContent = `${fieldLabels[node.attrs.kind as NodeKind]}: ${node.attrs.value || '(empty)'}`; };
      updateSummary();
      const syncEditable = (readOnly: boolean) => {
        input.readOnly = readOnly;
        apply.hidden = readOnly;
      };
      input.oninput = () => {
        if (input.value === node.attrs.value) fieldDrafts.delete(node.attrs.key); else fieldDrafts.set(node.attrs.key, input.value);
      };
      input.onfocus = () => {
        newGroup();
        const pos = getPos();
        if (pos !== undefined) view.dispatch(view.state.tr.setSelection(NodeSelection.create(view.state.doc, pos)));
      };
      input.onblur = () => newGroup();
      input.onkeydown = event => {
        if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 's') {
          event.preventDefault();
          apply.click();
          void flush().then(ok => { if (ok) latest.current.onSave(); });
        }
        if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'z') {
          event.preventDefault();
          if (fieldDrafts.has(node.attrs.key)) showIssue('Apply this field draft before using document Undo, or change it in Source.', { range: { start: node.attrs.start, end: node.attrs.end } });
          else void history(event.shiftKey);
        }
        if (event.key === 'Enter' && (event.metaKey || event.ctrlKey)) { event.preventDefault(); apply.click(); }
      };
      apply.onclick = () => {
        if (latest.current.readOnly) return;
        newGroup();
        drafts.set(node.attrs.key, input.value);
        fieldDrafts.set(node.attrs.key, input.value);
        node = node.type.create({ ...node.attrs, value: input.value });
        const pos = getPos();
        if (pos !== undefined) view.dispatch(view.state.tr.setNodeMarkup(pos, undefined, node.attrs).setMeta('visualField', true));
        updateSummary(); schedule();
      };
      details.append(summary, label, help, apply, open);
      if (node.attrs.kind === 'include') {
        const include = window.document.createElement('button');
        include.type = 'button'; include.textContent = latest.current.onInclude ? 'Open included file' : 'Locate include in Source';
        include.onclick = () => latest.current.onInclude ? latest.current.onInclude(node.attrs.value) : sourceFor(node);
        details.append(include);
      }
      dom.append(details);
      syncEditable(!!latest.current.readOnly);
      fieldViews.add(syncEditable);
      return {
        dom, stopEvent: () => true, ignoreMutation: () => true,
        update(next) {
          if (next.type !== node.type || next.attrs.key !== node.attrs.key) return false;
          node = next; updateSummary();
          if (!fieldDrafts.has(node.attrs.key)) input.value = node.attrs.value;
          return true;
        },
        destroy() { fieldViews.delete(syncEditable); },
      };
    }
    async function history(redo: boolean) {
      if (latest.current.readOnly) return;
      newGroup();
      if (sending) { showIssue('Wait for the current edit to be accepted before Undo.'); return; }
      if (drafts.size && !await flush()) return;
      if (drafts.size || fieldDrafts.size) { showIssue('Apply or resolve the retained draft before Undo.'); return; }
      try { await latest.current.onUndo(redo); } catch (error) { showIssue(error instanceof Error ? error.message : String(error)); }
    }
    const view = new EditorView(mount, {
      state: EditorState.create({ schema, doc: documentNode(base, entries, drafts, keptEmpty), plugins: [keymap({
        'Mod-z': () => { void history(false); return true; },
        'Mod-Shift-z': () => { void history(true); return true; },
        'Mod-y': () => { void history(true); return true; },
        'Mod-s': () => { void flush().then(ok => { if (ok) latest.current.onSave(); }); return true; },
        'Mod-b': () => { void controller.current?.format('strong'); return true; },
        'Mod-i': () => { void controller.current?.format('emphasis'); return true; },
        Backspace: () => deleteText(true),
        Delete: () => deleteText(false),
        Enter: () => enter(),
      })] }),
      attributes: { role: 'textbox', 'aria-label': 'Visual document', 'aria-multiline': 'true', spellcheck: 'true', class: 'visual-document' },
      editable: () => !latest.current.readOnly,
      nodeViews: { field: fieldView, protected: protectedView, setup: protectedView },
      handleTextInput: (_view, from, to, value) => replaceSelection(value, from, to),
      handlePaste: (_view, event) => {
        event.preventDefault(); newGroup();
        const text = event.clipboardData?.getData('text/plain');
        return text === undefined ? true : replaceSelection(text);
      },
      handleDrop: () => { showIssue('Move content in Source to preserve exact structure.'); return true; },
      clipboardTextSerializer: slice => {
        let text = '';
        slice.content.descendants(node => {
          if (node.type.name === 'space') text += ' ';
          else if (node.isText) text += node.text;
          else if (node.type.name === 'field') text += node.attrs.value;
        });
        return text;
      },
      handleDOMEvents: {
        focus: () => { newGroup(); return false; },
        blur: () => { newGroup(); schedule(); return false; },
        compositionend: () => { schedule(); return false; },
        cut: (_view, event) => {
          const clipboard = (event as ClipboardEvent).clipboardData;
          if (!clipboard) return false;
          event.preventDefault(); newGroup();
          const leafText = (leaf: PMNode) => leaf.type.name === 'space' ? ' ' : leaf.type.name === 'field' ? leaf.attrs.value : '';
          clipboard.setData('text/plain', view.state.doc.textBetween(view.state.selection.from, view.state.selection.to, '\n\n', leafText));
          replaceSelection('');
          return true;
        },
      },
      dispatchTransaction(transaction: Transaction) {
        const rebuildMeta = transaction.getMeta('visualRebuild') === true;
        const fieldMeta = transaction.getMeta('visualField') === true;
        const draftMeta = transaction.getMeta('visualDraft') === true;
        if (transaction.docChanged && !rebuildMeta && !fieldMeta && !draftMeta && structure(view.state.doc) !== structure(transaction.doc)) {
          showIssue('That change would remove or rearrange source structure. Edit the exact region in Source instead.');
          return;
        }
        const next = view.state.apply(transaction);
        view.updateState(next);
        if (transaction.docChanged && !rebuildMeta) { remember(next.doc); schedule(); }
      },
    });
    refresh.current = document => {
      if (document.fileId === base.fileId && document.projection.revision === base.projection.revision) return;
      if (sending) { deferred = document; return; }
      if (!adopt(document)) deferred = document;
    };
    controller.current = {
      retry() {
        deferred = null;
        blocked = false;
        void flush();
      },
      source() { latest.current.onSource(rangeForSelection()); },
      async format(kind) {
        const callback = latest.current.onFormat;
        if (!callback || latest.current.readOnly) return;
        if (view.state.selection.empty) { showIssue('Select literal text to format.'); return; }
        if (sending || drafts.size || fieldDrafts.size) { showIssue('Wait for text edits to be accepted, and apply open field drafts before formatting.'); return; }
        if (!sync()) return;
        const doc = view.state.doc;
        const from = resolvePoint(doc, view.state.selection.from);
        const to = resolvePoint(doc, view.state.selection.to);
        if (!from || !to) { showIssue('Select literal text to format.'); return; }
        const values = payloads(doc);
        const keys: string[] = [];
        const ranges: { nodeId: number; from: number; to: number }[] = [];
        let unsafe = false;
        doc.nodesBetween(view.state.selection.from, view.state.selection.to, node => {
          if (node.type.name === 'field' || node.type.name === 'protected' || node.type.name === 'setup') unsafe = true;
          if (node.type.name !== 'payload') return;
          const key = node.attrs.key as string;
          if (keys.includes(key)) return;
          const entry = entryFor(key);
          if (!entry || literalKind[entry.node.kind] !== true) { unsafe = true; return; }
          keys.push(key);
          ranges.push({
            nodeId: entry.node.id,
            from: from.key === key ? from.offset : 0,
            to: to.key === key ? to.offset : (values.get(key)?.length ?? 0),
          });
        });
        if (unsafe || !ranges.length || ranges.some(range => range.from >= range.to)) {
          showIssue('Select literal text without protected content to format.');
          return;
        }
        // The formatter rewrites exactly the raw bytes behind the first range, so the landing node is derived from
        // the source instead of being guessed from repeated text.
        const firstEntry = entryFor(keys[0]);
        const firstSelected = (values.get(keys[0]) ?? '').slice(ranges[0].from, ranges[0].to);
        const baseText = new SourceText(base.source);
        const contentRaw = firstEntry ? baseText.slice(firstEntry.node.content.start, firstEntry.node.content.end) : '';
        const byteFrom = firstEntry ? literalByteOffset(contentRaw, ranges[0].from) : null;
        const byteTo = firstEntry ? literalByteOffset(contentRaw, ranges[0].to) : null;
        const expectedStart = firstEntry && byteFrom !== null ? firstEntry.node.content.start + byteFrom : null;
        const rawSelected = firstEntry && byteFrom !== null && byteTo !== null
          ? baseText.slice(firstEntry.node.content.start + byteFrom, firstEntry.node.content.start + byteTo) : null;
        sending = true;
        setPending(true);
        newGroup();
        try {
          const returned = await callback({ kind, ranges }, actionGroup());
          if (!alive) return;
          base = returned;
          entries = keyedEntries(returned);
          pruneKeptEmpty();
          const wrapper = kind === 'strong' ? '\\textbf{' : '\\emph{';
          const landingRange = expectedStart !== null && byteFrom !== null && byteTo !== null
            ? { start: expectedStart, end: expectedStart + wrapper.length + (byteTo - byteFrom) + 1 } : null;
          let landing: Point | null = null;
          if (landingRange && rawSelected !== null && firstSelected) {
            const bounds = landingRange;
            const raw = new SourceText(returned.source).slice(bounds.start, bounds.end);
            if (raw === `${wrapper}${rawSelected}}`) {
              const keysById = new Map(keyedEntries(returned).map(entry => [entry.node.id, entry.key]));
              const exact = returned.projection.nodes.filter(node => node.kind === kind && node.editable
                && node.source.start === bounds.start && node.source.end === bounds.end && node.text === firstSelected);
              if (exact.length === 1) landing = { key: keysById.get(exact[0].id)!, offset: firstSelected.length };
            }
          }
          rebuild(landing ? { anchor: landing, head: landing } : null);
          if (landing) setIssue(null);
          else showIssue('Formatted. No single node matched the exact formatted source range, so the cursor was left alone; open the source region to continue there.', { range: landingRange ?? rangeForSelection() });
        } catch (error) {
          showIssue(error instanceof Error ? error.message : String(error));
        } finally {
          sending = false;
          if (alive) setPending(drafts.size > 0);
        }
      },
    };
    syncReadOnly.current = () => {
      const readOnly = !!latest.current.readOnly;
      for (const syncView of fieldViews) syncView(readOnly);
      view.updateState(view.state);
    };
    return () => {
      alive = false;
      clearTimeout(timer);
      refresh.current = () => {};
      syncReadOnly.current = () => {};
      controller.current = null;
      fieldViews.clear();
      view.destroy();
    };
  }, []);

  useEffect(() => { refresh.current(props.document); }, [props.document]);
  const readOnly = useRef(props.readOnly);
  useEffect(() => {
    if (readOnly.current === props.readOnly) return;
    readOnly.current = props.readOnly;
    syncReadOnly.current();
  }, [props.readOnly]);

  return <section className="visual-editor" aria-label="Visual editing">
    <div className="visual-tools" role="toolbar" aria-label="Visual document actions">
      {props.onFormat && !props.readOnly && <>
        <button type="button" aria-keyshortcuts="Meta+B" onMouseDown={event => event.preventDefault()} onClick={() => controller.current?.format('strong')}>Bold</button>
        <button type="button" aria-keyshortcuts="Meta+I" onMouseDown={event => event.preventDefault()} onClick={() => controller.current?.format('emphasis')}>Italic</button>
      </>}
      <button type="button" onMouseDown={event => event.preventDefault()} onClick={() => controller.current?.source()}>Edit selection in Source</button>
      <span className="visual-edit-state" role="status">{props.readOnly ? 'Read only' : pending ? 'Accepting edits…' : 'Source-preserving editing'}</span>
    </div>
    {issue && <div className="visual-issue" role="alert">
      <p>{issue.message}</p>
      <div className="visual-issue-actions">
        <button type="button" onClick={() => props.onSource(issue.range)}>Open exact source</button>
        {issue.retry && <button type="button" onClick={() => controller.current?.retry()}>Retry draft</button>}
        <button type="button" onClick={() => setIssue(null)}>Dismiss</button>
      </div>
      {retained && <details><summary>Retained draft text</summary><textarea aria-label="Retained Visual draft; copy before resolving in Source" readOnly value={retained} /></details>}
    </div>}
    <div className="visual-scroll"><div ref={host} className="visual-mount" /></div>
  </section>;
}
