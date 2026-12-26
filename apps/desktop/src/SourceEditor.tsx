import {
  forwardRef,
  useImperativeHandle,
  useId,
  useLayoutEffect,
  useRef,
} from 'react';
import {
  autocompletion,
  closeCompletion,
  completionKeymap,
  snippetCompletion,
  type Completion,
  type CompletionContext,
  type CompletionResult,
  type CompletionSource,
} from '@codemirror/autocomplete';
import { defaultKeymap, simplifySelection } from '@codemirror/commands';
import {
  HighlightStyle,
  StreamLanguage,
  bracketMatching,
  foldGutter,
  foldKeymap,
  foldService,
  indentOnInput,
  indentService,
  indentUnit,
  syntaxHighlighting,
  type IndentContext,
} from '@codemirror/language';
import { stex } from '@codemirror/legacy-modes/mode/stex';
import {
  closeSearchPanel,
  highlightSelectionMatches,
  search,
  searchKeymap,
  searchPanelOpen,
} from '@codemirror/search';
import {
  Annotation,
  Compartment,
  EditorSelection,
  EditorState,
  Transaction,
  type Extension,
  type Line,
  type SelectionRange,
  type Text,
  type TransactionSpec,
} from '@codemirror/state';
import {
  Decoration,
  EditorView,
  ViewPlugin,
  drawSelection,
  dropCursor,
  highlightActiveLine,
  highlightActiveLineGutter,
  highlightSpecialChars,
  keymap,
  lineNumbers,
  rectangularSelection,
  type DecorationSet,
  type KeyBinding,
  type ViewUpdate,
} from '@codemirror/view';
import { tags } from '@lezer/highlight';
import type { CompletionItem, SourceChange, SourceEditorHandle, SourceEditorProps } from './editor';
import './SourceEditor.css';

type PropsRef = { current: SourceEditorProps };

const TYPING_GROUP_MS = 750;
const externalUpdate = Annotation.define<boolean>();
const readOnlyCompartment = new Compartment();

const stexLanguage = StreamLanguage.define(stex);

const latexHighlightStyle = HighlightStyle.define([
  { tag: tags.comment, color: 'var(--secondary)', fontStyle: 'italic' },
  { tag: [tags.keyword, tags.tagName], color: 'var(--accent)' },
  { tag: tags.atom, color: 'var(--secondary)' },
  { tag: [tags.string, tags.number], color: 'var(--text)' },
  { tag: tags.bracket, color: 'var(--secondary)' },
  { tag: tags.standard(tags.variableName), color: 'var(--text)' },
  { tag: tags.special(tags.variableName), color: 'var(--accent)' },
  { tag: tags.invalid, color: 'var(--error)' },
]);

const isApple =
  typeof navigator !== 'undefined' && /Mac|iPhone|iPad|iPod/.test(navigator.userAgent);
const primaryKey = isApple ? 'Command' : 'Control';
const shortcutHint = `Shortcuts: ${primaryKey}+S saves, ${primaryKey}+Z undoes, ${primaryKey}+Shift+Z redoes, ${primaryKey}+F finds.`;

interface EnvToken {
  kind: 'begin' | 'end';
  name: string;
  start: number;
  end: number;
}

interface FoldRange {
  from: number;
  to: number;
}

type Position = { from: number; to: number; insert: string };

function isEscaped(text: string, index: number): boolean {
  let slashCount = 0;
  for (let i = index - 1; i >= 0 && text.charCodeAt(i) === 92; i -= 1) slashCount += 1;
  return slashCount % 2 === 1;
}

function stripComment(text: string): string {
  for (let i = 0; i < text.length; i += 1) {
    if (text.charCodeAt(i) === 37 && !isEscaped(text, i)) return text.slice(0, i);
  }
  return text;
}

function envTokens(line: Line): EnvToken[] {
  const text = stripComment(line.text);
  const tokens: EnvToken[] = [];
  const pattern = /\\(begin|end)\s*\{([^{}]*)\}/g;
  let match: RegExpExecArray | null;
  while ((match = pattern.exec(text))) {
    tokens.push({
      kind: match[1] === 'begin' ? 'begin' : 'end',
      name: match[2],
      start: line.from + match.index,
      end: line.from + match.index + match[0].length,
    });
  }
  return tokens;
}

function findEnvEnd(state: EditorState, token: EnvToken): EnvToken | null {
  let depth = 1;
  for (let number = state.doc.lineAt(token.start).number; number <= state.doc.lines; number += 1) {
    for (const candidate of envTokens(state.doc.line(number))) {
      if (candidate.start <= token.start || candidate.name !== token.name) continue;
      if (candidate.kind === 'begin') depth += 1;
      else if (--depth === 0) return candidate;
    }
  }
  return null;
}

function findEnvStart(state: EditorState, token: EnvToken): EnvToken | null {
  let depth = 1;
  for (let number = state.doc.lineAt(token.start).number; number >= 1; number -= 1) {
    const tokens = envTokens(state.doc.line(number));
    for (let i = tokens.length - 1; i >= 0; i -= 1) {
      const candidate = tokens[i];
      if (candidate.start >= token.start || candidate.name !== token.name) continue;
      if (candidate.kind === 'end') depth += 1;
      else if (--depth === 0) return candidate;
    }
  }
  return null;
}

function findUnclosedBrace(text: string): number | null {
  let depth = 0;
  let candidate = -1;
  for (let i = 0; i < text.length; i += 1) {
    const code = text.charCodeAt(i);
    if (code === 92) {
      i += 1;
      continue;
    }
    if (code === 123) {
      if (depth === 0) candidate = i;
      depth += 1;
    } else if (code === 125 && depth > 0) {
      depth -= 1;
      if (depth === 0) candidate = -1;
    }
  }
  return depth > 0 ? candidate : null;
}

function findMatchingBrace(state: EditorState, open: number): number | null {
  const openLine = state.doc.lineAt(open);
  let depth = 0;
  for (let number = openLine.number; number <= state.doc.lines; number += 1) {
    const line = state.doc.line(number);
    const text = stripComment(line.text);
    for (let i = number === openLine.number ? open - line.from : 0; i < text.length; i += 1) {
      const code = text.charCodeAt(i);
      if (code === 92) {
        i += 1;
        continue;
      }
      if (code === 123) depth += 1;
      else if (code === 125) {
        depth -= 1;
        if (depth === 0) return line.from + i;
      }
    }
  }
  return null;
}

function computeFoldRange(state: EditorState, lineStart: number): FoldRange | null {
  const line = state.doc.lineAt(lineStart);
  for (const token of envTokens(line)) {
    if (token.kind !== 'begin') continue;
    const end = findEnvEnd(state, token);
    if (end && end.start > line.to) return { from: line.to, to: end.start };
  }
  const open = findUnclosedBrace(stripComment(line.text));
  if (open !== null) {
    const from = line.from + open;
    const close = findMatchingBrace(state, from);
    if (close !== null && close > line.to) return { from: from + 1, to: close };
  }
  return null;
}

const foldCache = new WeakMap<Text, Map<number, FoldRange | null>>();

function foldableLine(state: EditorState, lineStart: number): FoldRange | null {
  let cached = foldCache.get(state.doc);
  if (!cached) {
    cached = new Map();
    foldCache.set(state.doc, cached);
  }
  if (cached.has(lineStart)) return cached.get(lineStart) ?? null;
  const range = computeFoldRange(state, lineStart);
  cached.set(lineStart, range);
  return range;
}

function leadingWidth(text: string): number {
  let width = 0;
  while (width < text.length) {
    const code = text.charCodeAt(width);
    if (code !== 32 && code !== 9) break;
    width += 1;
  }
  return width;
}

function beginDepth(text: string): number {
  let depth = 0;
  for (const match of text.matchAll(/\\(begin|end)\s*\{[^{}]*\}/g)) {
    depth += match[1] === 'begin' ? 1 : -1;
  }
  return Math.max(0, depth);
}

function latexIndent(context: IndentContext, pos: number): number {
  const { state } = context;
  const line = state.doc.lineAt(pos);
  if (line.number === 1) return 0;
  const unit = context.unit;
  let number = line.number - 1;
  let previous: Line | null = null;
  while (number >= 1) {
    const candidate = state.doc.line(number);
    if (stripComment(candidate.text).trim()) {
      previous = candidate;
      break;
    }
    number -= 1;
  }
  if (!previous) return 0;
  const previousIndent = leadingWidth(previous.text);
  const current = stripComment(line.text).trim();
  if (current.startsWith('\\end') || current.startsWith('}')) {
    return Math.max(0, previousIndent - unit);
  }
  return previousIndent + unit * beginDepth(stripComment(previous.text));
}

function isHighSurrogate(code: number): boolean {
  return code >= 0xd800 && code <= 0xdbff;
}

function isLowSurrogate(code: number): boolean {
  return code >= 0xdc00 && code <= 0xdfff;
}

function prefixEndsMidPair(text: string, index: number): boolean {
  return (
    index > 0 &&
    index < text.length &&
    isLowSurrogate(text.charCodeAt(index)) &&
    isHighSurrogate(text.charCodeAt(index - 1))
  );
}

function suffixStartsMidPair(text: string, length: number, suffixLength: number): boolean {
  if (suffixLength === 0 || suffixLength >= length) return false;
  const index = length - suffixLength;
  return isLowSurrogate(text.charCodeAt(index)) && isHighSurrogate(text.charCodeAt(index - 1));
}

function commonChange(oldText: string, newText: string): Position {
  const oldLength = oldText.length;
  const newLength = newText.length;
  const limit = Math.min(oldLength, newLength);
  let start = 0;
  while (start < limit && oldText.charCodeAt(start) === newText.charCodeAt(start)) start += 1;
  let suffix = 0;
  while (
    suffix < limit - start &&
    oldText.charCodeAt(oldLength - 1 - suffix) === newText.charCodeAt(newLength - 1 - suffix)
  ) {
    suffix += 1;
  }
  while (start > 0 && (prefixEndsMidPair(oldText, start) || prefixEndsMidPair(newText, start))) {
    start -= 1;
  }
  while (
    suffix > 0 &&
    (suffixStartsMidPair(oldText, oldLength, suffix) ||
      suffixStartsMidPair(newText, newLength, suffix))
  ) {
    suffix -= 1;
  }
  return {
    from: start,
    to: oldLength - suffix,
    insert: newText.slice(start, newLength - suffix),
  };
}

function clampPosition(value: number, length: number): number {
  if (!Number.isFinite(value)) return 0;
  return Math.max(0, Math.min(Math.trunc(value), length));
}

type ItemKind = 'command' | 'environment' | 'citation' | 'reference';

const ITEM_KIND: Record<string, ItemKind> = {
  command: 'command',
  macro: 'command',
  function: 'command',
  snippet: 'command',
  environment: 'environment',
  env: 'environment',
  citation: 'citation',
  cite: 'citation',
  'citation-key': 'citation',
  citationkey: 'citation',
  reference: 'reference',
  ref: 'reference',
  label: 'reference',
  xref: 'reference',
};

function itemKind(item: CompletionItem): ItemKind | null {
  return ITEM_KIND[(item.type ?? '').trim().toLowerCase()] ?? null;
}

const STANDARD_COMMANDS = [
  'documentclass',
  'usepackage',
  'RequirePackage',
  'begin',
  'end',
  'title',
  'author',
  'date',
  'maketitle',
  'thanks',
  'section',
  'subsection',
  'subsubsection',
  'paragraph',
  'subparagraph',
  'chapter',
  'part',
  'appendix',
  'tableofcontents',
  'listoffigures',
  'listoftables',
  'label',
  'ref',
  'eqref',
  'pageref',
  'autoref',
  'cref',
  'Cref',
  'cite',
  'citep',
  'citet',
  'citealp',
  'parencite',
  'textcite',
  'autocite',
  'nocite',
  'footnote',
  'text',
  'textbf',
  'textit',
  'emph',
  'texttt',
  'textrm',
  'textsf',
  'textsc',
  'underline',
  'mbox',
  'hbox',
  'vbox',
  'includegraphics',
  'caption',
  'centering',
  'raggedright',
  'hline',
  'cline',
  'toprule',
  'midrule',
  'bottomrule',
  'cmidrule',
  'multicolumn',
  'multirow',
  'item',
  'newpage',
  'clearpage',
  'pagebreak',
  'linebreak',
  'newline',
  'noindent',
  'par',
  'medskip',
  'smallskip',
  'bigskip',
  'vspace',
  'hspace',
  'frac',
  'dfrac',
  'tfrac',
  'sqrt',
  'left',
  'right',
  'big',
  'Big',
  'bigl',
  'bigr',
  'mathrm',
  'mathbf',
  'mathit',
  'mathbb',
  'mathcal',
  'mathfrak',
  'operatorname',
  'si',
  'SI',
  'num',
  'ang',
  'url',
  'href',
  'input',
  'include',
  'includeonly',
  'geometry',
  'setlength',
  'addtolength',
  'newcommand',
  'renewcommand',
  'providecommand',
  'def',
  'let',
  'newenvironment',
  'renewenvironment',
  'usetikzlibrary',
  'tikzset',
  'pgfplotsset',
  'addplot',
  'draw',
  'node',
  'fill',
  'path',
  'coordinate',
  'legend',
  'setmainfont',
  'setsansfont',
  'setmonofont',
  'fontsize',
  'linespread',
  'selectfont',
  'bibliography',
  'bibliographystyle',
  'printbibliography',
  'addbibresource',
  'bm',
  'boxed',
  'tag',
  'notag',
  'nonumber',
  'qquad',
  'quad',
  'dots',
  'ldots',
  'cdots',
  'vdots',
  'ddots',
  'times',
  'cdot',
  'pm',
  'mp',
  'leq',
  'geq',
  'neq',
  'approx',
  'sim',
  'to',
  'rightarrow',
  'leftarrow',
  'infty',
  'partial',
  'nabla',
  'sum',
  'prod',
  'int',
  'oint',
  'lim',
  'log',
  'ln',
  'exp',
  'sin',
  'cos',
  'tan',
  'alpha',
  'beta',
  'gamma',
  'delta',
  'epsilon',
  'theta',
  'lambda',
  'mu',
  'pi',
  'sigma',
  'phi',
  'omega',
  'Gamma',
  'Delta',
  'Theta',
  'Lambda',
  'Pi',
  'Sigma',
  'Phi',
  'Omega',
] as const;

const STANDARD_ENVIRONMENTS = [
  'document',
  'abstract',
  'figure',
  'figure*',
  'table',
  'table*',
  'tabular',
  'tabular*',
  'tabularx',
  'longtable',
  'equation',
  'equation*',
  'align',
  'align*',
  'gather',
  'gather*',
  'multline',
  'split',
  'cases',
  'matrix',
  'pmatrix',
  'bmatrix',
  'vmatrix',
  'Vmatrix',
  'smallmatrix',
  'array',
  'itemize',
  'enumerate',
  'description',
  'theorem',
  'lemma',
  'corollary',
  'proposition',
  'definition',
  'remark',
  'example',
  'proof',
  'minipage',
  'center',
  'flushleft',
  'flushright',
  'quote',
  'quotation',
  'verse',
  'verbatim',
  'lstlisting',
  'minted',
  'tikzpicture',
  'axis',
  'comment',
  'thebibliography',
] as const;

const SNIPPETS: readonly (readonly [string, string])[] = [
  ['begin', 'begin\\{${1:environment}\\}\n\t${0}\n\\end\\{${1:environment}\\}'],
  ['section', 'section\\{${}\\}'],
  ['subsection', 'subsection\\{${}\\}'],
  ['label', 'label\\{${}\\}'],
  ['cite', 'cite\\{${}\\}'],
  ['ref', 'ref\\{${}\\}'],
  ['frac', 'frac\\{${}\\}\\{${}\\}'],
  ['sqrt', 'sqrt\\{${}\\}'],
  ['textbf', 'textbf\\{${}\\}'],
  ['textit', 'textit\\{${}\\}'],
  ['emph', 'emph\\{${}\\}'],
  ['includegraphics', 'includegraphics[width=\\linewidth]\\{${}\\}'],
  ['url', 'url\\{${}\\}'],
  ['item', 'item ${}'],
  ['footnote', 'footnote\\{${}\\}'],
];

const snippetOptions: Record<string, Completion | undefined> = {};
for (const [label, template] of SNIPPETS) {
  snippetOptions[label] = snippetCompletion(template, { label, detail: 'snippet' });
}
const staticCommandOptions: Completion[] = STANDARD_COMMANDS.map(
  (label) => snippetOptions[label] ?? { label, detail: 'command' },
);
const staticEnvironmentOptions: Completion[] = STANDARD_ENVIRONMENTS.map((label) => ({
  label,
  detail: 'environment',
}));

function commandOptions(items: readonly CompletionItem[]): Completion[] {
  const options = [...staticCommandOptions];
  const seen = new Set(options.map((option) => option.label));
  for (const item of items) {
    if (itemKind(item) !== 'command') continue;
    const label = item.label.trim().replace(/^\\+/, '');
    if (!label || seen.has(label)) continue;
    seen.add(label);
    options.push({ label, detail: item.detail ?? item.type, type: item.type });
  }
  return options;
}

function environmentOptions(items: readonly CompletionItem[]): Completion[] {
  const options = [...staticEnvironmentOptions];
  const seen = new Set(options.map((option) => option.label));
  for (const item of items) {
    if (itemKind(item) !== 'environment') continue;
    const label = item.label.trim();
    if (!label || seen.has(label)) continue;
    seen.add(label);
    options.push({ label, detail: item.detail ?? item.type, type: item.type });
  }
  return options;
}

function keyOptions(items: readonly CompletionItem[], kind: ItemKind): Completion[] {
  const options: Completion[] = [];
  const seen = new Set<string>();
  for (const item of items) {
    const itemType = itemKind(item);
    if (itemType !== null && itemType !== kind) continue;
    const label = item.label.trim();
    if (!label || seen.has(label)) continue;
    seen.add(label);
    options.push({ label, detail: item.detail ?? item.type, type: item.type });
  }
  return options;
}

function keyFieldFrom(field: string, pos: number): number {
  const segment = field.slice(field.lastIndexOf(',') + 1);
  const leading = segment.length - segment.trimStart().length;
  return pos - (segment.length - leading);
}

function completionResult(
  from: number,
  options: Completion[],
  validFor: RegExp,
): CompletionResult | null {
  return options.length ? { from, options, validFor } : null;
}

function createCompletionSource(propsRef: PropsRef): CompletionSource {
  return (context: CompletionContext): CompletionResult | null => {
    const items = propsRef.current.completions ?? [];
    const line = context.state.doc.lineAt(context.pos);
    const before = line.text.slice(0, context.pos - line.from);
    if (stripComment(before).length !== before.length) return null;

    const citation = /(?:^|[^a-zA-Z])\\(?:cite|citep|citet|citealp|citeauthor|citeyear|parencite|textcite|autocite|footcite|nocite|citealt|Cite)\*?(?:\[[^\]]*\])*\{[^{}]*$/.exec(
      before,
    );
    if (citation) {
      const open = citation[0].lastIndexOf('{');
      const field = citation[0].slice(open + 1);
      return completionResult(
        keyFieldFrom(field, context.pos),
        keyOptions(items, 'citation'),
        /^[^,}\s]*$/,
      );
    }

    const reference = /(?:^|[^a-zA-Z])\\(?:ref|eqref|pageref|autoref|nameref|vref|cref|Cref|label)\*?\{[^{}]*$/.exec(
      before,
    );
    if (reference) {
      const open = reference[0].lastIndexOf('{');
      const field = reference[0].slice(open + 1);
      return completionResult(
        keyFieldFrom(field, context.pos),
        keyOptions(items, 'reference'),
        /^[^,}\s]*$/,
      );
    }

    const environment = /\\begin\s*\{[a-zA-Z*]*$/.exec(before) ?? /\\end\s*\{[a-zA-Z*]*$/.exec(before);
    if (environment) {
      const open = environment[0].lastIndexOf('{');
      const from = context.pos - (environment[0].length - open - 1);
      return completionResult(from, environmentOptions(items), /^[a-zA-Z*]*$/);
    }

    const command = /\\[a-zA-Z]*$/.exec(before);
    if (command) {
      return completionResult(
        context.pos - (command[0].length - 1),
        commandOptions(items),
        /^[a-zA-Z]*$/,
      );
    }

    return null;
  };
}

function sourceChangeFor(transaction: Transaction, group: string): SourceChange | null {
  let from = -1;
  let to = -1;
  let newFrom = -1;
  let newTo = -1;
  transaction.changes.iterChanges((fromA, toA, fromB, toB) => {
    if (from < 0) {
      from = fromA;
      newFrom = fromB;
    }
    to = toA;
    newTo = toB;
  });
  if (from < 0 || (from === to && newFrom === newTo)) return null;
  return {
    from,
    to,
    replacement: transaction.newDoc.sliceString(newFrom, newTo),
    group,
  };
}

function addCursorLine(view: EditorView, direction: -1 | 1): boolean {
  const { state } = view;
  const added: SelectionRange[] = [];
  const occupied = new Set(state.selection.ranges.map((range) => range.head));
  for (const range of state.selection.ranges) {
    const line = state.doc.lineAt(range.head);
    const targetNumber = line.number + direction;
    if (targetNumber < 1 || targetNumber > state.doc.lines) continue;
    const target = state.doc.line(targetNumber);
    const column = Math.min(range.head - line.from, target.length);
    const head = target.from + column;
    if (occupied.has(head) || state.selection.ranges.some((r) => head >= r.from && head <= r.to)) {
      continue;
    }
    occupied.add(head);
    added.push(EditorSelection.cursor(head));
  }
  if (!added.length) return false;
  const ranges = [...state.selection.ranges, ...added].sort(
    (a, b) => a.from - b.from || a.head - b.head,
  );
  view.dispatch({
    selection: EditorSelection.create(ranges),
    scrollIntoView: true,
    userEvent: 'select',
  });
  return true;
}

function envMatches(view: EditorView): DecorationSet {
  const { state } = view;
  if (state.selection.ranges.length !== 1) return Decoration.none;
  const pos = state.selection.main.head;
  const line = state.doc.lineAt(pos);
  const token = envTokens(line).find((candidate) => pos >= candidate.start && pos <= candidate.end);
  if (!token) return Decoration.none;
  const match = token.kind === 'begin' ? findEnvEnd(state, token) : findEnvStart(state, token);
  if (!match) return Decoration.none;
  const ranges = [
    Decoration.mark({ class: 'cm-env-match' }).range(token.start, token.end),
    Decoration.mark({ class: 'cm-env-match' }).range(match.start, match.end),
  ].sort((a, b) => a.from - b.from);
  return Decoration.set(ranges);
}

const envMatchPlugin = ViewPlugin.fromClass(
  class {
    decorations: DecorationSet;

    constructor(view: EditorView) {
      this.decorations = envMatches(view);
    }

    update(update: ViewUpdate) {
      if (update.docChanged || update.selectionSet) this.decorations = envMatches(update.view);
    }
  },
  { decorations: (plugin) => plugin.decorations },
);

function createGroupPrefix(): string {
  const cryptoApi = globalThis.crypto;
  if (cryptoApi && typeof cryptoApi.randomUUID === 'function') return cryptoApi.randomUUID();
  const bytes = new Uint8Array(16);
  if (cryptoApi && typeof cryptoApi.getRandomValues === 'function') {
    cryptoApi.getRandomValues(bytes);
  } else {
    for (let i = 0; i < bytes.length; i += 1) bytes[i] = Math.floor(Math.random() * 256);
  }
  let prefix = '';
  for (const byte of bytes) prefix += byte.toString(16).padStart(2, '0');
  return prefix;
}

export const SourceEditor = forwardRef<SourceEditorHandle, SourceEditorProps>(
  function SourceEditor(props, ref) {
    const mountRef = useRef<HTMLDivElement | null>(null);
    const viewRef = useRef<EditorView | null>(null);
    const propsRef = useRef(props);
    propsRef.current = props;

    const prefixRef = useRef<string | null>(null);
    if (prefixRef.current === null) prefixRef.current = createGroupPrefix();
    const counterRef = useRef(0);
    const typingRef = useRef<{ group: string; time: number } | null>(null);
    const initializedRef = useRef(false);
    const lastFileIdRef = useRef<string | null>(null);
    const lastSourceRef = useRef<string | null>(null);
    const lastRevisionRef = useRef<number | null>(null);
    const hintId = useId();

    useLayoutEffect(() => {
      const mount = mountRef.current;
      if (!mount) return;
      const nextGroup = () => {
        counterRef.current += 1;
        return `${prefixRef.current}:${counterRef.current}`;
      };
      const updateListener = EditorView.updateListener.of((update) => {
        if (update.focusChanged) typingRef.current = null;
        let previousGroup: string | null = null;
        let previousTyping = false;
        for (const transaction of update.transactions) {
          if (!transaction.docChanged || transaction.annotation(externalUpdate)) continue;
          const event = transaction.annotation(Transaction.userEvent) ?? '';
          const typing =
            event.startsWith('input.type') ||
            event === 'input' ||
            event === 'delete.backward' ||
            event === 'delete.forward';
          let group: string;
          if (!event && previousTyping && previousGroup !== null) {
            group = previousGroup;
          } else if (typing) {
            const now = Date.now();
            const current = typingRef.current;
            if (current && now - current.time <= TYPING_GROUP_MS) {
              current.time = now;
              group = current.group;
            } else {
              group = nextGroup();
              typingRef.current = { group, time: now };
            }
          } else {
            typingRef.current = null;
            group = nextGroup();
          }
          const change = sourceChangeFor(transaction, group);
          if (change) propsRef.current.onChange(change);
          previousGroup = group;
          previousTyping = typing || (!event && previousTyping);
        }
        if (!update.state.selection.eq(update.startState.selection)) {
          if (!update.docChanged) typingRef.current = null;
          const main = update.state.selection.main;
          propsRef.current.onSelection?.(main.from, main.to);
        }
      });

      const extensions: Extension = [
        lineNumbers(),
        highlightActiveLineGutter(),
        highlightSpecialChars(),
        foldGutter({ openText: '⌄', closedText: '›' }),
        foldService.of((state, lineStart) => foldableLine(state, lineStart)),
        drawSelection(),
        dropCursor(),
        rectangularSelection(),
        highlightActiveLine(),
        highlightSelectionMatches(),
        EditorState.allowMultipleSelections.of(true),
        EditorState.tabSize.of(2),
        indentUnit.of('  '),
        EditorState.languageData.of(() => [{ indentOnInput: /^\s*(?:\}|\\end\b)/ }]),
        indentOnInput(),
        indentService.of(latexIndent),
        syntaxHighlighting(latexHighlightStyle),
        stexLanguage,
        bracketMatching(),
        search({ top: true }),
        autocompletion({
          override: [createCompletionSource(propsRef)],
          activateOnTyping: true,
          icons: false,
          defaultKeymap: false,
        }),
        envMatchPlugin,
        readOnlyCompartment.of([
          EditorState.readOnly.of(propsRef.current.readOnly === true),
          EditorView.editable.of(propsRef.current.readOnly !== true),
        ]),
        EditorView.contentAttributes.of({
          'aria-label': 'LaTeX source',
          'aria-describedby': hintId,
        }),
        EditorView.domEventHandlers({
          beforeinput(event) {
            if (event.inputType === 'historyUndo' || event.inputType === 'historyRedo') {
              event.preventDefault();
              return true;
            }
            return false;
          },
        }),
        updateListener,
        keymap.of([
          {
            key: 'Mod-s',
            preventDefault: true,
            run: () => {
              propsRef.current.onSave();
              return true;
            },
          },
          {
            key: 'Mod-z',
            preventDefault: true,
            run: () => {
              typingRef.current = null;
              propsRef.current.onUndo(false);
              return true;
            },
          },
          {
            key: 'Mod-Shift-z',
            preventDefault: true,
            run: () => {
              typingRef.current = null;
              propsRef.current.onUndo(true);
              return true;
            },
          },
          {
            key: 'Mod-y',
            preventDefault: true,
            run: () => {
              typingRef.current = null;
              propsRef.current.onUndo(true);
              return true;
            },
          },
          { key: 'Mod-Alt-ArrowUp', run: (view) => addCursorLine(view, -1) },
          { key: 'Mod-Alt-ArrowDown', run: (view) => addCursorLine(view, 1) },
          ...completionKeymap,
          { key: 'Escape', run: simplifySelection },
          ...searchKeymap.filter((binding: KeyBinding) => binding.key !== 'Mod-Alt-g'),
          ...foldKeymap,
          ...defaultKeymap,
        ]),
      ];

      const view = new EditorView({
        state: EditorState.create({
          doc: propsRef.current.document.source,
          extensions,
        }),
        parent: mount,
      });
      viewRef.current = view;

      return () => {
        view.destroy();
        viewRef.current = null;
      };
    }, [hintId]);

    useLayoutEffect(() => {
      const view = viewRef.current;
      if (!view) return;
      const document = props.document;
      const fileId = document.fileId;
      const source = document.source;
      const revision = document.projection.revision;
      if (!initializedRef.current) {
        initializedRef.current = true;
        lastFileIdRef.current = fileId;
        lastSourceRef.current = source;
        lastRevisionRef.current = revision;
        return;
      }
      const fileChanged = fileId !== lastFileIdRef.current;
      const sourceChanged = source !== lastSourceRef.current;
      const revisionChanged = revision !== lastRevisionRef.current;
      lastFileIdRef.current = fileId;
      lastSourceRef.current = source;
      lastRevisionRef.current = revision;
      if (!fileChanged && !sourceChanged && !revisionChanged) return;

      if (fileChanged) {
        typingRef.current = null;
        const current = view.state.doc.toString();
        const spec: TransactionSpec = {
          selection: { anchor: 0 },
          effects: EditorView.scrollIntoView(0, { y: 'start' }),
          annotations: externalUpdate.of(true),
        };
        if (current !== source) spec.changes = { from: 0, to: view.state.doc.length, insert: source };
        view.dispatch(spec);
        closeCompletion(view);
        if (searchPanelOpen(view.state)) closeSearchPanel(view);
        return;
      }

      const current = view.state.doc.toString();
      if (current === source) return;
      typingRef.current = null;
      view.dispatch({
        changes: commonChange(current, source),
        annotations: externalUpdate.of(true),
      });
    }, [props.document]);

    useLayoutEffect(() => {
      const view = viewRef.current;
      if (!view) return;
      const readOnly = props.readOnly === true;
      typingRef.current = null;
      if (readOnly) closeCompletion(view);
      view.dispatch({
        effects: readOnlyCompartment.reconfigure([
          EditorState.readOnly.of(readOnly),
          EditorView.editable.of(!readOnly),
        ]),
      });
    }, [props.readOnly]);

    useImperativeHandle(
      ref,
      () => ({
        focus() {
          viewRef.current?.focus();
        },
        select(from, to = from) {
          const view = viewRef.current;
          if (!view) return;
          const length = view.state.doc.length;
          const anchor = clampPosition(from, length);
          const head = clampPosition(to, length);
          view.dispatch({
            selection: EditorSelection.range(anchor, head),
            effects: EditorView.scrollIntoView(anchor, { y: 'nearest' }),
          });
          view.focus();
        },
        replaceSelection(text) {
          const view = viewRef.current;
          if (!view || propsRef.current.readOnly) return;
          typingRef.current = null;
          view.dispatch(view.state.replaceSelection(text));
          view.focus();
        },
        goToLine(line) {
          const view = viewRef.current;
          if (!view) return;
          const target = Number.isFinite(line) ? Math.trunc(line) : 1;
          const number = Math.max(1, Math.min(target, view.state.doc.lines));
          const pos = view.state.doc.line(number).from;
          view.dispatch({
            selection: EditorSelection.cursor(pos),
            effects: EditorView.scrollIntoView(pos, { y: 'center' }),
          });
          view.focus();
        },
        getText() {
          return viewRef.current?.state.doc.toString() ?? propsRef.current.document.source;
        },
      }),
      [],
    );

    return (
      <div className="source-editor">
        <p className="source-editor-hint" id={hintId}>
          {shortcutHint}
        </p>
        <div className="source-editor-mount" ref={mountRef} />
      </div>
    );
  },
);
