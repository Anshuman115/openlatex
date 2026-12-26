import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'react';
import type { CSSProperties, ChangeEvent, FormEvent } from 'react';
import type {
  PdfAnnotationData,
  PdfDocumentLoadingTask,
  PdfDocumentProxy,
  PdfJsModule,
  PdfPageProxy,
  PdfPageRef,
  PdfRenderTask,
  PdfTextContent,
  PdfTextContentItem,
  PdfTextItem,
  PdfTextLayer,
  PdfViewport,
  PdfWorker,
  PdfWorkerPort,
} from './pdfjs';
import './PdfViewer.css';

export interface PdfArtifact {
  id: string;
  bytes: Uint8Array;
  sourceRevision: number | null;
  configuration: string;
  stale: boolean;
}

// Selection rects and points are PDF user-space points (origin bottom-left),
// taken from viewport.convertToPdfPoint, so page rotation is already applied.
export interface PdfSelectionRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface PdfSelectionItem {
  /** Index into the page text items returned by PDF.js getTextContent. */
  index: number;
  text: string;
  transform: number[];
  width: number;
  height: number;
}

export interface PdfSelection {
  artifactId: string;
  page: number;
  text: string;
  rects: PdfSelectionRect[];
  items: PdfSelectionItem[];
  point?: { x: number; y: number };
}

export interface PdfPageGeometry {
  artifactId: string;
  page: number;
  /** Page box in PDF points, before rotation. */
  width: number;
  height: number;
  rotation: number;
  items: PdfSelectionItem[];
}

export interface PdfViewerProps {
  artifact: PdfArtifact | null;
  documentKey?: string;
  onNavigateSource?: (selection: PdfSelection) => void;
  onEdit?: (selection: PdfSelection) => void;
  onOpenExternal?: (url: string) => void;
  onGeometry?: (geometry: PdfPageGeometry) => void;
  onSaveCopy?: () => void;
}

const PDFJS_MODULE_URL = '/pdfjs/pdf.mjs';
const PDFJS_WORKER_URL = '/pdfjs/pdf.worker.mjs';
const PDFJS_CMAP_URL = '/pdfjs/cmaps/';
const PDFJS_STANDARD_FONTS_URL = '/pdfjs/standard_fonts/';
const PDFJS_WASM_URL = '/pdfjs/wasm/';
const PDFJS_ICC_URL = '/pdfjs/iccs/';
const WORKER_READY_ACTION = 'ready';
const WORKER_READY_TIMEOUT_MS = 15_000;
const MAX_PARALLEL_RENDERS = 2;
const MAX_DEVICE_PIXEL_RATIO = 2;
const MAX_CANVAS_AREA = 16 * 1024 * 1024;
const MAX_CANVAS_DIMENSION = 8192;
const CSS_UNITS = 96 / 72;
const PAGE_PADDING = 16;
const MAX_FIND_MATCHES = 500;
const FIND_STATUS_INTERVAL_MS = 80;
const PAGE_PREFETCH_MARGIN = 1600;

interface PdfBox {
  left: number;
  top: number;
  width: number;
  height: number;
}

interface PageDims {
  width: number;
  height: number;
  rotation: number;
}

interface PageSearchIndex {
  text: string;
  map: number[];
  charEntry: number[];
  entryStart: number[];
}

interface PageTextData {
  content: PdfTextContent;
  entries: Array<{ rawIndex: number; item: PdfTextItem }>;
  positions: Map<number, number>;
  divItems: WeakMap<Element, number>;
  searchIndex: PageSearchIndex | null;
}

interface PdfPageLink {
  key: string;
  box: PdfBox;
  kind: 'internal' | 'external' | 'unsupported';
  label: string;
  page?: number;
  url?: string;
  explanation?: string;
}

interface PdfFindHit {
  page: number;
  index: number;
  rects: PdfSelectionRect[];
}

interface PageHost {
  module: PdfJsModule;
  doc: PdfDocumentProxy;
  artifactId: string;
  numPages: number;
  lanes: RenderLanes;
  pageText: Map<number, PageTextData>;
  viewports: Map<number, PdfViewport>;
  geometryPages: Set<number>;
  loadText: (pageNumber: number) => Promise<PageTextData>;
  reportDims: (pageNumber: number, dims: PageDims) => void;
  reportViewport: (pageNumber: number, viewport: PdfViewport | null) => void;
  reportError: (pageNumber: number, message: string) => void;
  publishGeometry: (pageNumber: number, geometry: PdfPageGeometry) => void;
  activateLink: (link: PdfPageLink) => void;
}

interface OpenedDocument {
  doc: PdfDocumentProxy;
  loadingTask: PdfDocumentLoadingTask;
  worker: Worker;
  blobUrl: string | null;
}

interface PdfSession {
  doc: PdfDocumentProxy;
  loadingTask: PdfDocumentLoadingTask;
  worker: Worker;
  blobUrl: string | null;
  numPages: number;
  unit: { width: number; height: number };
  host: PageHost;
}

interface SelectionState {
  selection: PdfSelection;
  left: number;
  top: number;
}

interface FindState {
  status: 'idle' | 'searching' | 'ready' | 'failed';
  query: string;
  progress: number;
  hits: PdfFindHit[];
  active: number;
  message: string | null;
}

type ZoomChoice = 'fit-width' | 'fit-page' | '0.5' | '0.75' | '1' | '1.25' | '1.5' | '2' | '3';

const ZOOM_CHOICES: ReadonlyArray<{ value: ZoomChoice; label: string }> = [
  { value: 'fit-width', label: 'Fit width' },
  { value: 'fit-page', label: 'Fit page' },
  { value: '0.5', label: '50%' },
  { value: '0.75', label: '75%' },
  { value: '1', label: '100%' },
  { value: '1.25', label: '125%' },
  { value: '1.5', label: '150%' },
  { value: '2', label: '200%' },
  { value: '3', label: '300%' },
];

const IDLE_FIND: FindState = {
  status: 'idle',
  query: '',
  progress: 0,
  hits: [],
  active: -1,
  message: null,
};

const EMPTY_HITS: readonly PdfFindHit[] = [];

class RenderLanes {
  readonly #lanes: Promise<void>[];
  #next = 0;

  constructor(count: number) {
    this.#lanes = Array.from({ length: Math.max(1, count) }, () => Promise.resolve());
  }

  run<T>(task: () => Promise<T>): Promise<T> {
    const lane = this.#next;
    this.#next = (this.#next + 1) % this.#lanes.length;
    const result = this.#lanes[lane].then(task);
    this.#lanes[lane] = result.then(
      () => undefined,
      () => undefined,
    );
    return result;
  }
}

function messageOf(cause: unknown): string {
  if (cause instanceof Error && cause.message) return cause.message;
  if (typeof cause === 'string' && cause.length > 0) return cause;
  return 'Unknown error';
}

function isTextItem(value: PdfTextContentItem): value is PdfTextItem {
  return typeof value === 'object' && value !== null && 'str' in value;
}

function isPdfModule(value: unknown): value is PdfJsModule {
  if (typeof value !== 'object' || value === null) return false;
  // Named boundary cast: the dynamically loaded module is verified field by field.
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.getDocument === 'function' &&
    typeof candidate.PDFWorker === 'function' &&
    typeof candidate.TextLayer === 'function'
  );
}

let pdfModulePromise: Promise<PdfJsModule> | null = null;

function loadPdfModule(): Promise<PdfJsModule> {
  pdfModulePromise ??= (async () => {
    // A static import cannot work: the audited engine is an external asset
    // outside the module graph, so it must not be bundled or rewritten.
    const loaded: unknown = await import(/* @vite-ignore */ PDFJS_MODULE_URL);
    if (!isPdfModule(loaded)) {
      throw new Error(`The PDF engine at ${PDFJS_MODULE_URL} did not expose the audited API.`);
    }
    return loaded;
  })().catch((cause: unknown) => {
    pdfModulePromise = null;
    throw cause;
  });
  return pdfModulePromise;
}

function startPdfWorker(url: string): Promise<Worker> {
  return new Promise<Worker>((resolve, reject) => {
    let worker: Worker;
    try {
      worker = new Worker(url, { type: 'module' });
    } catch (cause) {
      reject(new Error(`The PDF worker could not be created: ${messageOf(cause)}`));
      return;
    }
    const finish = () => {
      window.clearTimeout(timer);
      worker.removeEventListener('message', onMessage);
      worker.removeEventListener('error', onError);
    };
    const onMessage = (event: MessageEvent) => {
      const data: unknown = event.data;
      if (typeof data !== 'object' || data === null) return;
      if (!('action' in data) || data.action !== WORKER_READY_ACTION) return;
      finish();
      resolve(worker);
    };
    const onError = () => {
      finish();
      worker.terminate();
      reject(new Error('The PDF worker script could not be loaded.'));
    };
    const timer = window.setTimeout(() => {
      finish();
      worker.terminate();
      reject(new Error('The PDF worker did not report ready in time.'));
    }, WORKER_READY_TIMEOUT_MS);
    worker.addEventListener('message', onMessage);
    worker.addEventListener('error', onError);
  });
}

async function acquireWorker(module: PdfJsModule): Promise<{
  worker: Worker;
  pdfWorker: PdfWorker;
  blobUrl: string | null;
}> {
  const assetUrl = new URL(PDFJS_WORKER_URL, document.baseURI).href;
  // pdf.js accepts a browser Worker as its message port; the declared port type
  // only describes the members PDF.js uses, so the runtime object is compatible.
  let assetFailure: unknown = null;
  try {
    const worker = await startPdfWorker(assetUrl);
    return {
      worker,
      pdfWorker: new module.PDFWorker({ port: worker as unknown as PdfWorkerPort }),
      blobUrl: null,
    };
  } catch (cause) {
    assetFailure = cause;
  }
  // Some WebView builds refuse module workers over the application scheme. The
  // same audited bytes run from a local blob worker in that case, still without
  // eval; this needs worker-src 'self' blob: and connect-src 'self'.
  let localUrl: string;
  try {
    const response = await fetch(assetUrl);
    if (!response.ok) throw new Error(`the worker asset returned HTTP ${response.status}`);
    localUrl = URL.createObjectURL(
      new Blob([await response.text()], { type: 'text/javascript' }),
    );
  } catch (cause) {
    throw new Error(
      `The PDF worker at ${PDFJS_WORKER_URL} could not be started. ${messageOf(assetFailure)} ${messageOf(cause)}`,
    );
  }
  try {
    const worker = await startPdfWorker(localUrl);
    return {
      worker,
      pdfWorker: new module.PDFWorker({ port: worker as unknown as PdfWorkerPort }),
      blobUrl: localUrl,
    };
  } catch (cause) {
    URL.revokeObjectURL(localUrl);
    throw new Error(
      `The PDF worker at ${PDFJS_WORKER_URL} could not be started. ${messageOf(assetFailure)} ${messageOf(cause)}`,
    );
  }
}

async function openPdfDocument(module: PdfJsModule, bytes: Uint8Array): Promise<OpenedDocument> {
  if (!(bytes instanceof Uint8Array)) {
    throw new Error('The compiled PDF was not provided as a Uint8Array.');
  }
  const acquired = await acquireWorker(module);
  let loadingTask: PdfDocumentLoadingTask | null = null;
  try {
    loadingTask = module.getDocument({
      data: bytes.slice(),
      worker: acquired.pdfWorker,
      useSystemFonts: false,
      cMapUrl: PDFJS_CMAP_URL,
      cMapPacked: true,
      standardFontDataUrl: PDFJS_STANDARD_FONTS_URL,
      wasmUrl: PDFJS_WASM_URL,
      iccUrl: PDFJS_ICC_URL,
      useWasm: true,
      enableXfa: false,
      stopAtErrors: false,
    });
    const doc = await loadingTask.promise;
    return { doc, loadingTask, worker: acquired.worker, blobUrl: acquired.blobUrl };
  } catch (cause) {
    acquired.worker.terminate();
    if (acquired.blobUrl) URL.revokeObjectURL(acquired.blobUrl);
    if (loadingTask) void loadingTask.destroy().catch(() => undefined);
    throw cause;
  }
}

async function disposeOpened(opened: OpenedDocument): Promise<void> {
  opened.worker.terminate();
  if (opened.blobUrl) URL.revokeObjectURL(opened.blobUrl);
  try {
    await opened.loadingTask.destroy();
  } catch {
    // The transport is already gone when loading failed before setup finished.
  }
}

function pageCssSize(unit: { width: number; height: number }, scale: number): {
  width: number;
  height: number;
} {
  // Floors match the PDF.js text layer, which rounds its own size down to 1px.
  return {
    width: Math.max(1, Math.floor(unit.width * scale)),
    height: Math.max(1, Math.floor(unit.height * scale)),
  };
}

function canvasPixelRatio(width: number, height: number): number {
  if (width <= 0 || height <= 0) return 1;
  let ratio = Math.min(window.devicePixelRatio || 1, MAX_DEVICE_PIXEL_RATIO);
  ratio = Math.min(ratio, MAX_CANVAS_DIMENSION / width, MAX_CANVAS_DIMENSION / height);
  if (width * height * ratio * ratio > MAX_CANVAS_AREA) {
    ratio = Math.sqrt(MAX_CANVAS_AREA / (width * height));
  }
  return Math.max(ratio, 0.05);
}

function applyMatrix(matrix: number[], x: number, y: number): [number, number] {
  return [
    matrix[0] * x + matrix[2] * y + matrix[4],
    matrix[1] * x + matrix[3] * y + matrix[5],
  ];
}

function viewportPoint(viewport: PdfViewport, x: number, y: number): [number, number] {
  const point = viewport.convertToViewportPoint(x, y);
  return [point[0], point[1]];
}

function boundsOf(points: Array<[number, number]>): PdfSelectionRect {
  const xs = points.map(point => point[0]);
  const ys = points.map(point => point[1]);
  const x = Math.min(...xs);
  const y = Math.min(...ys);
  return {
    x,
    y,
    width: Math.max(...xs) - x,
    height: Math.max(...ys) - y,
  };
}

function pdfRectToViewportBox(viewport: PdfViewport, rect: number[]): PdfBox | null {
  if (!Array.isArray(rect) || rect.length < 4) return null;
  const [x0, y0, x1, y1] = rect;
  if (![x0, y0, x1, y1].every(value => typeof value === 'number' && Number.isFinite(value))) {
    return null;
  }
  const points: Array<[number, number]> = [
    viewportPoint(viewport, x0, y0),
    viewportPoint(viewport, x1, y0),
    viewportPoint(viewport, x1, y1),
    viewportPoint(viewport, x0, y1),
  ];
  const bounds = boundsOf(points);
  if (bounds.width <= 0 || bounds.height <= 0) return null;
  return { left: bounds.x, top: bounds.y, width: bounds.width, height: bounds.height };
}

function pdfBoxToViewportBox(viewport: PdfViewport, box: PdfSelectionRect): PdfBox {
  const points: Array<[number, number]> = [
    viewportPoint(viewport, box.x, box.y),
    viewportPoint(viewport, box.x + box.width, box.y),
    viewportPoint(viewport, box.x + box.width, box.y + box.height),
    viewportPoint(viewport, box.x, box.y + box.height),
  ];
  const bounds = boundsOf(points);
  return { left: bounds.x, top: bounds.y, width: bounds.width, height: bounds.height };
}

function pageDimsOf(page: PdfPageProxy, viewport: PdfViewport): PageDims {
  const rawWidth = viewport.rawDims.pageWidth * page.userUnit;
  const rawHeight = viewport.rawDims.pageHeight * page.userUnit;
  const swapped = viewport.rotation % 180 !== 0;
  return {
    width: swapped ? rawHeight : rawWidth,
    height: swapped ? rawWidth : rawHeight,
    rotation: viewport.rotation,
  };
}

function safeHttpUrl(value: string): string | null {
  try {
    const url = new URL(value);
    return url.protocol === 'http:' || url.protocol === 'https:' ? url.href : null;
  } catch {
    return null;
  }
}

function protocolOf(value: string): string {
  try {
    return new URL(value).protocol || 'unknown';
  } catch {
    return 'unknown';
  }
}

function isPageRef(value: unknown): value is PdfPageRef {
  if (typeof value !== 'object' || value === null) return false;
  // Named boundary cast: a destination's page reference is validated before use.
  const candidate = value as { num?: unknown; gen?: unknown };
  return typeof candidate.num === 'number' && typeof candidate.gen === 'number';
}

async function resolveDestinationPage(
  doc: PdfDocumentProxy,
  destination: unknown,
  numPages: number,
): Promise<number | null> {
  let explicit: unknown = destination;
  if (typeof destination === 'string') {
    explicit = await doc.getDestination(destination);
  }
  if (!Array.isArray(explicit) || explicit.length === 0) return null;
  const pageRef: unknown = explicit[0];
  let page: number;
  if (typeof pageRef === 'number') {
    page = pageRef + 1;
  } else if (isPageRef(pageRef)) {
    page = (await doc.getPageIndex(pageRef)) + 1;
  } else {
    return null;
  }
  return page >= 1 && page <= numPages ? page : null;
}

async function buildLinks(
  host: PageHost,
  viewport: PdfViewport,
  annotations: readonly PdfAnnotationData[],
): Promise<PdfPageLink[]> {
  const links: PdfPageLink[] = [];
  for (const [index, annotation] of annotations.entries()) {
    if (annotation.subtype !== 'Link') continue;
    const box = pdfRectToViewportBox(viewport, annotation.rect);
    if (!box) continue;
    const key = `${index}:link`;
    if (annotation.dest !== undefined && annotation.dest !== null) {
      let page: number | null = null;
      try {
        page = await resolveDestinationPage(host.doc, annotation.dest, host.numPages);
      } catch {
        page = null;
      }
      if (page === null) {
        links.push({
          key,
          box,
          kind: 'unsupported',
          label: 'Link destination unavailable',
          explanation: 'This link points to a destination that could not be resolved in this PDF.',
        });
      } else {
        links.push({ key, box, kind: 'internal', page, label: `Go to page ${page}` });
      }
      continue;
    }
    if (typeof annotation.url === 'string') {
      const safe = safeHttpUrl(annotation.url);
      if (safe) {
        links.push({ key, box, kind: 'external', url: safe, label: `Open ${safe} outside the reader` });
      } else {
        const protocol = protocolOf(annotation.url);
        links.push({
          key,
          box,
          kind: 'unsupported',
          label: `Link blocked (${protocol})`,
          explanation: `This link uses the ${protocol} protocol. Only http and https links are opened.`,
        });
      }
      continue;
    }
    if (typeof annotation.unsafeUrl === 'string') {
      const protocol = protocolOf(annotation.unsafeUrl);
      links.push({
        key,
        box,
        kind: 'unsupported',
        label: `Link blocked (${protocol})`,
        explanation: `This link uses the ${protocol} protocol. Only http and https links are opened.`,
      });
      continue;
    }
    if (annotation.action) {
      links.push({
        key,
        box,
        kind: 'unsupported',
        label: `Unsupported link action (${annotation.action})`,
        explanation: `This link uses the ${annotation.action} action, which the reader does not run.`,
      });
    }
  }
  return links;
}

function normalizeSearchText(value: string): string {
  let out = '';
  let lastWasSpace = true;
  for (const character of value) {
    if (/\s/.test(character)) {
      if (!lastWasSpace) {
        out += ' ';
        lastWasSpace = true;
      }
      continue;
    }
    out += character.toLowerCase();
    lastWasSpace = false;
  }
  return out.trim();
}

function buildSearchIndex(text: PageTextData): PageSearchIndex {
  let raw = '';
  const charEntry: number[] = [];
  const entryStart: number[] = [];
  text.entries.forEach((entry, index) => {
    entryStart.push(raw.length);
    const value = entry.item.str;
    for (let offset = 0; offset < value.length; offset++) charEntry.push(index);
    raw += value;
  });
  let normalized = '';
  const map: number[] = [];
  let lastWasSpace = true;
  for (let index = 0; index < raw.length; index++) {
    const character = raw[index];
    if (/\s/.test(character)) {
      if (!lastWasSpace) {
        normalized += ' ';
        map.push(index);
        lastWasSpace = true;
      }
      continue;
    }
    const lowered = character.toLowerCase();
    for (const loweredCharacter of lowered) {
      normalized += loweredCharacter;
      map.push(index);
    }
    lastWasSpace = false;
  }
  return { text: normalized, map, charEntry, entryStart };
}

function itemSubRect(item: PdfTextItem, from: number, to: number): PdfSelectionRect | null {
  const length = item.str.length;
  if (length === 0 || item.width <= 0 || item.height <= 0) return null;
  const start = Math.min(1, Math.max(0, from / length));
  const end = Math.min(1, Math.max(start, to / length));
  if (end - start <= 0) return null;
  const matrix = item.transform;
  // Item sizes are already in page units, while the matrix also carries the font size.
  const scaleX = Math.hypot(matrix[0], matrix[1]);
  const scaleY = Math.hypot(matrix[2], matrix[3]);
  if (scaleX === 0 || scaleY === 0) return null;
  const x0 = (item.width * start) / scaleX;
  const x1 = (item.width * end) / scaleX;
  const top = item.height / scaleY;
  const points: Array<[number, number]> = [
    applyMatrix(matrix, x0, 0),
    applyMatrix(matrix, x1, 0),
    applyMatrix(matrix, x1, top),
    applyMatrix(matrix, x0, top),
  ];
  const bounds = boundsOf(points);
  return bounds.width > 0 && bounds.height > 0 ? bounds : null;
}

function findPageMatches(text: PageTextData, query: string): PdfSelectionRect[][] {
  const needle = normalizeSearchText(query);
  if (needle.length === 0) return [];
  text.searchIndex ??= buildSearchIndex(text);
  const index = text.searchIndex;
  const matches: PdfSelectionRect[][] = [];
  let cursor = 0;
  while (cursor <= index.text.length - needle.length) {
    const at = index.text.indexOf(needle, cursor);
    if (at < 0) break;
    const ranges = new Map<number, { from: number; to: number }>();
    for (let position = at; position < at + needle.length; position++) {
      const rawIndex = index.map[position];
      if (rawIndex === undefined) continue;
      const entry = index.charEntry[rawIndex];
      if (entry === undefined) continue;
      const local = rawIndex - index.entryStart[entry];
      const existing = ranges.get(entry);
      if (existing) {
        existing.from = Math.min(existing.from, local);
        existing.to = Math.max(existing.to, local + 1);
      } else {
        ranges.set(entry, { from: local, to: local + 1 });
      }
    }
    const rects: PdfSelectionRect[] = [];
    for (const [entry, range] of [...ranges.entries()].sort((left, right) => left[0] - right[0])) {
      const resolved = text.entries[entry];
      if (!resolved) continue;
      const rect = itemSubRect(resolved.item, range.from, range.to);
      if (rect) rects.push(rect);
    }
    if (rects.length > 0) matches.push(rects);
    cursor = at + Math.max(needle.length, 1);
  }
  return matches;
}

function elementOf(node: Node): Element | null {
  if (node.nodeType === Node.ELEMENT_NODE) return node as Element;
  return node.parentElement;
}

function intersectRange(range: Range, node: Node): Range | null {
  if (!range.intersectsNode(node)) return null;
  const nodeRange = document.createRange();
  nodeRange.selectNodeContents(node);
  const result = document.createRange();
  if (range.compareBoundaryPoints(Range.START_TO_START, nodeRange) <= 0) {
    result.setStart(nodeRange.startContainer, nodeRange.startOffset);
  } else {
    result.setStart(range.startContainer, range.startOffset);
  }
  if (range.compareBoundaryPoints(Range.END_TO_END, nodeRange) >= 0) {
    result.setEnd(nodeRange.endContainer, nodeRange.endOffset);
  } else {
    result.setEnd(range.endContainer, range.endOffset);
  }
  return result.collapsed ? null : result;
}

interface PdfPageProps {
  host: PageHost;
  pageNumber: number;
  scale: number;
  unit: { width: number; height: number };
  hits: readonly PdfFindHit[];
  activeHit: number;
}

function PdfPage({ host, pageNumber, scale, unit, hits, activeHit }: PdfPageProps) {
  const pageRef = useRef<HTMLDivElement | null>(null);
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const textLayerRef = useRef<HTMLDivElement | null>(null);
  const [viewport, setViewport] = useState<PdfViewport | null>(null);
  const [links, setLinks] = useState<readonly PdfPageLink[]>([]);
  const [hitBoxes, setHitBoxes] = useState<
    ReadonlyArray<{ hit: PdfFindHit; boxes: PdfBox[] }>
  >([]);
  const [failure, setFailure] = useState<string | null>(null);

  const size = pageCssSize(unit, scale);
  const style: CSSProperties = { width: `${size.width}px`, height: `${size.height}px` };

  useEffect(() => {
    const pageElement = pageRef.current;
    const canvas = canvasRef.current;
    const textElement = textLayerRef.current;
    if (!pageElement || !canvas || !textElement) return;
    const context = canvas.getContext('2d', { alpha: false });
    if (!context) {
      setFailure('Canvas rendering is unavailable in this window.');
      return;
    }

    let cancelled = false;
    let renderTask: PdfRenderTask | null = null;
    let textLayer: PdfTextLayer | null = null;
    let pageProxy: PdfPageProxy | null = null;
    setFailure(null);
    setLinks([]);
    setViewport(null);

    void (async () => {
      try {
        const page = await host.doc.getPage(pageNumber);
        pageProxy = page;
        if (cancelled) return;
        const pageViewport = page.getViewport({ scale });
        host.reportDims(pageNumber, pageDimsOf(page, pageViewport));
        host.reportViewport(pageNumber, pageViewport);
        setViewport(pageViewport);

        pageElement.style.setProperty('--total-scale-factor', String(scale * page.userUnit));
        pageElement.style.setProperty('--scale-round-x', '1px');
        pageElement.style.setProperty('--scale-round-y', '1px');

        const width = Math.floor(pageViewport.width);
        const height = Math.floor(pageViewport.height);
        const pixelRatio = canvasPixelRatio(width, height);
        canvas.width = Math.max(1, Math.floor(width * pixelRatio));
        canvas.height = Math.max(1, Math.floor(height * pixelRatio));
        canvas.style.width = `${width}px`;
        canvas.style.height = `${height}px`;

        await host.lanes.run(async () => {
          if (cancelled) return;
          renderTask = page.render({
            canvasContext: context,
            viewport: pageViewport,
            background: '#ffffff',
            transform: pixelRatio === 1 ? null : [pixelRatio, 0, 0, pixelRatio, 0, 0],
          });
          await renderTask.promise;
        });
        if (cancelled) return;

        const text = await host.loadText(pageNumber);
        if (cancelled) return;
        host.publishGeometry(pageNumber, {
          artifactId: host.artifactId,
          page: pageNumber,
          width: page.view[2] - page.view[0],
          height: page.view[3] - page.view[1],
          rotation: page.rotate,
          items: text.entries.map(entry => ({
            index: entry.rawIndex,
            text: entry.item.str,
            transform: entry.item.transform,
            width: entry.item.width,
            height: entry.item.height,
          })),
        });
        if (text.entries.length > 0) {
          const layer = new host.module.TextLayer({
            textContentSource: text.content,
            container: textElement,
            viewport: pageViewport,
          });
          textLayer = layer;
          await layer.render();
          if (cancelled) return;
          const divs = layer.textDivs;
          for (let index = 0; index < divs.length && index < text.entries.length; index++) {
            text.divItems.set(divs[index], text.entries[index].rawIndex);
          }
        }

        const annotations = await page.getAnnotations({ intent: 'display' });
        if (cancelled) return;
        const pageLinks = await buildLinks(host, pageViewport, annotations);
        if (cancelled) return;
        setLinks(pageLinks);
      } catch (cause) {
        if (!cancelled) {
          const message = messageOf(cause);
          setFailure(message);
          host.reportError(pageNumber, message);
        }
      }
    })();

    return () => {
      cancelled = true;
      renderTask?.cancel();
      textLayer?.cancel();
      textElement.replaceChildren();
      pageProxy?.cleanup();
      host.reportViewport(pageNumber, null);
      canvas.width = 0;
      canvas.height = 0;
    };
  }, [host, pageNumber, scale]);

  useEffect(() => {
    if (!viewport) {
      setHitBoxes([]);
      return;
    }
    setHitBoxes(
      hits.map(hit => ({
        hit,
        boxes: hit.rects.map(rect => pdfBoxToViewportBox(viewport, rect)),
      })),
    );
  }, [viewport, hits]);

  return (
    <div className="pdf-page" ref={pageRef} style={style} data-pdf-page={pageNumber}>
      <canvas ref={canvasRef} className="pdf-page-canvas" aria-hidden="true" />
      <div className="pdf-page-highlights" aria-hidden="true">
        {hitBoxes.map(({ hit, boxes }) =>
          boxes.map((box, index) => (
            <span
              key={`${hit.index}:${index}`}
              className="pdf-find-hit"
              data-active={hit.index === activeHit}
              style={{
                left: `${box.left}px`,
                top: `${box.top}px`,
                width: `${box.width}px`,
                height: `${box.height}px`,
              }}
            />
          )),
        )}
      </div>
      <div className="pdf-text-layer" ref={textLayerRef} />
      <div className="pdf-page-links">
        {links.map(link => (
          <button
            key={link.key}
            type="button"
            className="pdf-page-link"
            style={{
              left: `${link.box.left}px`,
              top: `${link.box.top}px`,
              width: `${link.box.width}px`,
              height: `${link.box.height}px`,
            }}
            aria-label={link.label}
            title={link.url ?? link.label}
            onClick={() => host.activateLink(link)}
          />
        ))}
      </div>
      {failure && (
        <p className="pdf-page-failure" role="note">
          Page {pageNumber} could not be displayed. {failure}
        </p>
      )}
    </div>
  );
}

export function PdfViewer({
  artifact,
  documentKey,
  onNavigateSource,
  onEdit,
  onOpenExternal,
  onGeometry,
  onSaveCopy,
}: PdfViewerProps) {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const pagesRef = useRef<HTMLDivElement | null>(null);
  const pageInputRef = useRef<HTMLInputElement | null>(null);
  const shellsRef = useRef<Array<HTMLDivElement | null>>([]);
  const observerRef = useRef<IntersectionObserver | null>(null);
  const visibleRef = useRef<Set<number>>(new Set());
  const mountFrameRef = useRef<number | null>(null);
  const scrollFrameRef = useRef<number | null>(null);
  const layoutRef = useRef<{ tops: number[]; heights: number[] }>({ tops: [], heights: [] });
  const positionRef = useRef<{ page: number; ratio: number } | null>(null);
  const pendingScrollRef = useRef<{ page: number; ratio: number } | null>(null);
  const previousKeyRef = useRef<{ documentKey?: string; artifactId: string }>({
    documentKey: undefined,
    artifactId: '',
  });
  const sessionRef = useRef<PdfSession | null>(null);
  const searchTokenRef = useRef<{ cancelled: boolean } | null>(null);
  const scaleRef = useRef(1);
  const geometryRef = useRef(onGeometry);
  const externalRef = useRef(onOpenExternal);

  const [session, setSession] = useState<PdfSession | null>(null);
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [notice, setNotice] = useState('');
  const [pageErrors, setPageErrors] = useState<ReadonlyMap<number, string>>(new Map());
  const [dims, setDims] = useState<ReadonlyMap<number, PageDims>>(new Map());
  const [mounted, setMounted] = useState<readonly number[]>([]);
  const [zoom, setZoom] = useState<ZoomChoice>('fit-width');
  const [containerSize, setContainerSize] = useState({ width: 0, height: 0 });
  const [currentPage, setCurrentPage] = useState(1);
  const [pageDraft, setPageDraft] = useState('1');
  const [findText, setFindText] = useState('');
  const [find, setFind] = useState<FindState>(IDLE_FIND);
  const [selection, setSelection] = useState<SelectionState | null>(null);

  const totalPages = session?.numPages ?? 0;
  const ready = session !== null;

  const baseUnit = session?.unit ?? null;
  const fitWidthScale = useMemo(() => {
    if (!baseUnit) return 1;
    const available = Math.max(80, containerSize.width - 2 * PAGE_PADDING - 1);
    return Math.max(0.1, Math.round((available / baseUnit.width) * 1000) / 1000);
  }, [baseUnit, containerSize.width]);
  const fitPageScale = useMemo(() => {
    if (!baseUnit) return 1;
    const availableWidth = Math.max(80, containerSize.width - 2 * PAGE_PADDING - 1);
    const availableHeight = Math.max(80, containerSize.height - 2 * PAGE_PADDING - 1);
    const widthScale = availableWidth / baseUnit.width;
    const heightScale = availableHeight / baseUnit.height;
    return Math.max(0.1, Math.round(Math.min(widthScale, heightScale) * 1000) / 1000);
  }, [baseUnit, containerSize.width, containerSize.height]);

  const scale =
    zoom === 'fit-width'
      ? fitWidthScale
      : zoom === 'fit-page'
        ? fitPageScale
        : Math.max(0.1, Math.round(Number(zoom) * CSS_UNITS * 1000) / 1000);

  useEffect(() => {
    geometryRef.current = onGeometry;
  }, [onGeometry]);

  useEffect(() => {
    externalRef.current = onOpenExternal;
  }, [onOpenExternal]);

  useLayoutEffect(() => {
    sessionRef.current = session;
  }, [session]);

  const readPosition = useCallback((): { page: number; ratio: number } | null => {
    const scroller = scrollRef.current;
    const { tops, heights } = layoutRef.current;
    if (!scroller || tops.length === 0) return null;
    const top = scroller.scrollTop;
    let low = 0;
    let high = tops.length - 1;
    let found = 0;
    while (low <= high) {
      const middle = (low + high) >> 1;
      if (tops[middle] <= top + 1) {
        found = middle;
        low = middle + 1;
      } else {
        high = middle - 1;
      }
    }
    const height = heights[found] || 1;
    const ratio = Math.min(1, Math.max(0, (top - tops[found]) / height));
    return { page: found + 1, ratio };
  }, []);

  const scrollToPosition = useCallback((position: { page: number; ratio: number }) => {
    const scroller = scrollRef.current;
    const { tops, heights } = layoutRef.current;
    if (!scroller || tops.length === 0) return;
    const index = Math.min(Math.max(0, position.page - 1), tops.length - 1);
    const ratio = Math.min(1, Math.max(0, position.ratio));
    scroller.scrollTop = Math.max(0, tops[index] + ratio * (heights[index] || 0));
    positionRef.current = { page: index + 1, ratio };
    setCurrentPage(index + 1);
  }, []);

  const jumpToPage = useCallback(
    (page: number, ratio = 0) => {
      const total = sessionRef.current?.numPages ?? 1;
      const target = Math.min(Math.max(1, Math.round(page)), total);
      scrollToPosition({ page: target, ratio });
      setPageDraft(String(target));
    },
    [scrollToPosition],
  );

  const handleScroll = useCallback(() => {
    if (scrollFrameRef.current !== null) return;
    scrollFrameRef.current = requestAnimationFrame(() => {
      scrollFrameRef.current = null;
      const position = readPosition();
      if (!position) return;
      positionRef.current = position;
      setCurrentPage(current => (current === position.page ? current : position.page));
    });
  }, [readPosition]);

  const activateLink = useCallback(
    (link: PdfPageLink) => {
      if (link.kind === 'internal' && link.page !== undefined) {
        jumpToPage(link.page);
        setNotice(`Moved to page ${link.page} from an internal link.`);
        return;
      }
      if (link.kind === 'external' && link.url) {
        const handler = externalRef.current;
        if (!handler) {
          setNotice(`Web link: ${link.url}. This version does not open web links.`);
          return;
        }
        handler(link.url);
        setNotice(`Passed ${link.url} to the external-link handler.`);
        return;
      }
      setNotice(link.explanation ?? 'This link cannot be opened by the reader.');
    },
    [jumpToPage],
  );

  useEffect(() => {
    const element = scrollRef.current;
    if (!element) return;
    const update = () =>
      setContainerSize(previous =>
        previous.width === element.clientWidth && previous.height === element.clientHeight
          ? previous
          : { width: element.clientWidth, height: element.clientHeight },
      );
    update();
    const observer = new ResizeObserver(update);
    observer.observe(element);
    return () => observer.disconnect();
  }, [artifact]);

  useEffect(() => {
    if (!artifact) {
      sessionRef.current = null;
      setSession(null);
      setLoadError(null);
      setLoading(false);
      return;
    }
    let cancelled = false;
    let disposed = false;
    let opened: OpenedDocument | null = null;
    const previousDocumentKey = previousKeyRef.current.documentKey;
    const reset =
      documentKey !== undefined &&
      previousDocumentKey !== undefined &&
      documentKey !== previousDocumentKey;
    const retained = reset ? null : positionRef.current;
    previousKeyRef.current = { documentKey, artifactId: artifact.id };
    pendingScrollRef.current = retained;
    if (reset) {
      positionRef.current = null;
      setCurrentPage(1);
      setPageDraft('1');
      setZoom('fit-width');
    }
    sessionRef.current = null;
    setSession(null);
    setLoadError(null);
    setLoading(true);
    setPageErrors(new Map());
    setDims(new Map());
    setMounted([]);
    setFind(IDLE_FIND);
    setSelection(null);
    setNotice('');

    const dispose = async (target: OpenedDocument) => {
      if (disposed) return;
      disposed = true;
      await disposeOpened(target);
    };

    void (async () => {
      try {
        const module = await loadPdfModule();
        if (cancelled) return;
        opened = await openPdfDocument(module, artifact.bytes);
        if (cancelled) {
          await dispose(opened);
          return;
        }
        const firstPage = await opened.doc.getPage(1);
        if (cancelled) {
          await dispose(opened);
          return;
        }
        const unitViewport = firstPage.getViewport({ scale: 1 });
        const unit = { width: unitViewport.width, height: unitViewport.height };
        const documentProxy = opened.doc;
        const numPages = documentProxy.numPages;
        const lanes = new RenderLanes(MAX_PARALLEL_RENDERS);
        const pageText = new Map<number, PageTextData>();
        const viewports = new Map<number, PdfViewport>();
        const geometryPages = new Set<number>();
        const pendingText = new Map<number, Promise<PageTextData>>();

        const loadText = async (pageNumber: number): Promise<PageTextData> => {
          const cached = pageText.get(pageNumber);
          if (cached) return cached;
          const existing = pendingText.get(pageNumber);
          if (existing) return existing;
          const pending = (async () => {
            const page = await documentProxy.getPage(pageNumber);
            const content = await page.getTextContent();
            const entries: Array<{ rawIndex: number; item: PdfTextItem }> = [];
            const positions = new Map<number, number>();
            content.items.forEach((raw, rawIndex) => {
              if (!isTextItem(raw)) return;
              positions.set(rawIndex, entries.length);
              entries.push({ rawIndex, item: raw });
            });
            const data: PageTextData = {
              content,
              entries,
              positions,
              divItems: new WeakMap(),
              searchIndex: null,
            };
            pageText.set(pageNumber, data);
            return data;
          })();
          pendingText.set(pageNumber, pending);
          try {
            return await pending;
          } finally {
            pendingText.delete(pageNumber);
          }
        };

        const host: PageHost = {
          module,
          doc: documentProxy,
          artifactId: artifact.id,
          numPages,
          lanes,
          pageText,
          viewports,
          geometryPages,
          loadText,
          reportDims: (pageNumber, next) => {
            setDims(previous => {
              const existingDims = previous.get(pageNumber);
              if (
                existingDims &&
                existingDims.width === next.width &&
                existingDims.height === next.height &&
                existingDims.rotation === next.rotation
              ) {
                return previous;
              }
              const copy = new Map(previous);
              copy.set(pageNumber, next);
              return copy;
            });
          },
          reportViewport: (pageNumber, next) => {
            if (next) viewports.set(pageNumber, next);
            else viewports.delete(pageNumber);
          },
          reportError: (pageNumber, message) => {
            setPageErrors(previous => {
              const copy = new Map(previous);
              copy.set(pageNumber, message);
              return copy;
            });
          },
          publishGeometry: (pageNumber, geometry) => {
            if (geometryPages.has(pageNumber)) return;
            geometryPages.add(pageNumber);
            geometryRef.current?.(geometry);
          },
          activateLink,
        };

        const next: PdfSession = {
          doc: documentProxy,
          loadingTask: opened.loadingTask,
          worker: opened.worker,
          blobUrl: opened.blobUrl,
          numPages,
          unit,
          host,
        };
        sessionRef.current = next;
        setSession(next);
        setLoading(false);
      } catch (cause) {
        if (!cancelled) {
          setLoadError(messageOf(cause));
          setLoading(false);
        }
        if (opened) await dispose(opened);
      }
    })();

    return () => {
      cancelled = true;
      sessionRef.current = null;
      if (opened) void dispose(opened);
    };
  }, [artifact, documentKey, activateLink]);

  useEffect(() => {
    const scroller = scrollRef.current;
    if (!session || !scroller) return;
    visibleRef.current = new Set();
    const observer = new IntersectionObserver(
      entries => {
        for (const entry of entries) {
          const page = Number((entry.target as HTMLElement).dataset.pdfPage);
          if (!Number.isInteger(page) || page < 1) continue;
          if (entry.isIntersecting) visibleRef.current.add(page);
          else visibleRef.current.delete(page);
        }
        if (mountFrameRef.current !== null) return;
        mountFrameRef.current = requestAnimationFrame(() => {
          mountFrameRef.current = null;
          setMounted([...visibleRef.current].sort((left, right) => left - right));
        });
      },
      { root: scroller, rootMargin: `${PAGE_PREFETCH_MARGIN}px 0px` },
    );
    observerRef.current = observer;
    for (const element of shellsRef.current) {
      if (element) observer.observe(element);
    }
    return () => {
      observer.disconnect();
      observerRef.current = null;
      visibleRef.current = new Set();
      if (mountFrameRef.current !== null) {
        cancelAnimationFrame(mountFrameRef.current);
        mountFrameRef.current = null;
      }
      setMounted([]);
    };
  }, [session]);

  const registerShell = useCallback((pageNumber: number, element: HTMLDivElement | null) => {
    const previous = shellsRef.current[pageNumber - 1] ?? null;
    if (previous === element) return;
    if (previous) observerRef.current?.unobserve(previous);
    shellsRef.current[pageNumber - 1] = element;
    if (element) {
      observerRef.current?.observe(element);
    } else {
      visibleRef.current.delete(pageNumber);
    }
  }, []);

  // React detaches and reattaches callback refs whose identity changes, so each
  // page keeps one cached callback for the life of the reader.
  const shellCallbacksRef = useRef<Map<number, (element: HTMLDivElement | null) => void>>(
    new Map(),
  );

  function shellCallback(pageNumber: number): (element: HTMLDivElement | null) => void {
    const existing = shellCallbacksRef.current.get(pageNumber);
    if (existing) return existing;
    const callback = (element: HTMLDivElement | null) => registerShell(pageNumber, element);
    shellCallbacksRef.current.set(pageNumber, callback);
    return callback;
  }

  useLayoutEffect(() => {
    const scroller = scrollRef.current;
    const shells = shellsRef.current;
    if (!scroller) {
      layoutRef.current = { tops: [], heights: [] };
      return;
    }
    const scrollerRect = scroller.getBoundingClientRect();
    const tops: number[] = [];
    const heights: number[] = [];
    for (let index = 0; index < totalPages; index++) {
      const element = shells[index];
      if (!element) {
        tops.push(0);
        heights.push(0);
        continue;
      }
      const rect = element.getBoundingClientRect();
      tops.push(rect.top - scrollerRect.top + scroller.scrollTop);
      heights.push(rect.height);
    }
    layoutRef.current = { tops, heights };
  }, [session, scale, dims, totalPages]);

  useLayoutEffect(() => {
    if (!session) return;
    const target = pendingScrollRef.current ?? { page: 1, ratio: 0 };
    pendingScrollRef.current = null;
    scrollToPosition({ page: Math.min(target.page, session.numPages), ratio: target.ratio });
  }, [session, scrollToPosition]);

  useLayoutEffect(() => {
    if (scaleRef.current === scale) return;
    scaleRef.current = scale;
    const position = positionRef.current;
    if (position) scrollToPosition(position);
  }, [scale, scrollToPosition]);

  useEffect(() => {
    const input = pageInputRef.current;
    if (input && document.activeElement === input) return;
    setPageDraft(String(currentPage));
  }, [currentPage]);

  const readSelection = useCallback((): SelectionState | null => {
    const host = sessionRef.current?.host;
    const scroller = scrollRef.current;
    const pagesElement = pagesRef.current;
    const current = document.getSelection();
    if (!host || !scroller || !pagesElement || !current || current.isCollapsed) return null;
    if (current.rangeCount === 0) return null;
    const range = current.getRangeAt(0);
    if (!scroller.contains(range.commonAncestorContainer)) return null;
    const anchorElement = elementOf(range.startContainer);
    const pageElement = anchorElement?.closest<HTMLElement>('[data-pdf-page]') ?? null;
    if (!pageElement) return null;
    const pageNumber = Number(pageElement.dataset.pdfPage);
    const viewport = host.viewports.get(pageNumber);
    const text = host.pageText.get(pageNumber);
    if (!viewport || !text) return null;
    const pageBox = pageElement.getBoundingClientRect();
    const rects: PdfSelectionRect[] = [];
    const items = new Map<number, PdfSelectionItem>();
    let collected = '';
    let minLeft = Number.POSITIVE_INFINITY;
    let minTop = Number.POSITIVE_INFINITY;
    let maxRight = Number.NEGATIVE_INFINITY;
    for (const span of pageElement.querySelectorAll<HTMLElement>('.pdf-text-layer > span')) {
      const intersection = intersectRange(range, span);
      if (!intersection) continue;
      collected += intersection.toString();
      const rawIndex = text.divItems.get(span);
      if (rawIndex !== undefined && !items.has(rawIndex)) {
        const position = text.positions.get(rawIndex);
        if (position !== undefined) {
          const { item } = text.entries[position];
          items.set(rawIndex, {
            index: rawIndex,
            text: item.str,
            transform: item.transform,
            width: item.width,
            height: item.height,
          });
        }
      }
      for (const clientRect of intersection.getClientRects()) {
        if (clientRect.width <= 0.5 || clientRect.height <= 0.5) continue;
        const start = viewport.convertToPdfPoint(
          clientRect.left - pageBox.left,
          clientRect.top - pageBox.top,
        );
        const end = viewport.convertToPdfPoint(
          clientRect.right - pageBox.left,
          clientRect.bottom - pageBox.top,
        );
        rects.push({
          x: Math.min(start[0], end[0]),
          y: Math.min(start[1], end[1]),
          width: Math.abs(end[0] - start[0]),
          height: Math.abs(end[1] - start[1]),
        });
        minLeft = Math.min(minLeft, clientRect.left);
        minTop = Math.min(minTop, clientRect.top);
        maxRight = Math.max(maxRight, clientRect.right);
      }
    }
    const value = collected.trim();
    if (value.length === 0 || rects.length === 0) return null;
    const pagesBox = pagesElement.getBoundingClientRect();
    const first = rects[0];
    return {
      selection: {
        artifactId: host.artifactId,
        page: pageNumber,
        text: value,
        rects,
        items: [...items.values()],
        point: { x: first.x, y: first.y + first.height },
      },
      left: (minLeft + maxRight) / 2 - pagesBox.left,
      top: Math.max(4, minTop - pagesBox.top - 8),
    };
  }, []);

  useEffect(() => {
    const enabled = Boolean(onNavigateSource || onEdit);
    if (!session || !enabled) {
      setSelection(null);
      return;
    }
    let frame: number | null = null;
    const update = () => {
      frame = null;
      setSelection(readSelection());
    };
    const onChange = () => {
      if (frame !== null) return;
      frame = requestAnimationFrame(update);
    };
    document.addEventListener('selectionchange', onChange);
    return () => {
      document.removeEventListener('selectionchange', onChange);
      if (frame !== null) cancelAnimationFrame(frame);
      setSelection(null);
    };
  }, [session, onNavigateSource, onEdit, scale, readSelection]);

  const startSearch = useCallback(
    async (rawQuery: string) => {
      const host = sessionRef.current?.host;
      const query = rawQuery.trim();
      if (!host) return;
      if (query.length === 0) {
        setFind(IDLE_FIND);
        return;
      }
      if (searchTokenRef.current) searchTokenRef.current.cancelled = true;
      const token = { cancelled: false };
      searchTokenRef.current = token;
      setFind({ status: 'searching', query, progress: 0, hits: [], active: -1, message: null });
      const hits: PdfFindHit[] = [];
      let lastStatus = performance.now();
      try {
        for (let page = 1; page <= host.numPages; page++) {
          if (token.cancelled) return;
          const text = await host.loadText(page);
          if (token.cancelled) return;
          for (const match of findPageMatches(text, query)) {
            hits.push({ page, index: hits.length, rects: match });
            if (hits.length >= MAX_FIND_MATCHES) break;
          }
          const now = performance.now();
          if (now - lastStatus > FIND_STATUS_INTERVAL_MS) {
            setFind(previous =>
              previous.status === 'searching' && searchTokenRef.current === token
                ? { ...previous, progress: page, hits: [...hits] }
                : previous,
            );
            lastStatus = now;
          }
          if (hits.length >= MAX_FIND_MATCHES) break;
          await new Promise<void>(resolve => {
            window.setTimeout(resolve, 0);
          });
        }
        if (token.cancelled) return;
        searchTokenRef.current = null;
        setFind({
          status: 'ready',
          query,
          progress: host.numPages,
          hits,
          active: hits.length > 0 ? 0 : -1,
          message:
            hits.length >= MAX_FIND_MATCHES ? `Stopped after ${MAX_FIND_MATCHES} matches.` : null,
        });
        if (hits.length > 0) jumpToPage(hits[0].page);
      } catch (cause) {
        if (token.cancelled) return;
        searchTokenRef.current = null;
        setFind({
          status: 'failed',
          query,
          progress: 0,
          hits: [],
          active: -1,
          message: messageOf(cause),
        });
      }
    },
    [jumpToPage],
  );

  const cancelSearch = useCallback(() => {
    if (searchTokenRef.current) searchTokenRef.current.cancelled = true;
    searchTokenRef.current = null;
    setFind(previous =>
      previous.status === 'searching'
        ? {
            ...previous,
            status: 'ready',
            message:
              previous.hits.length > 0
                ? 'Search stopped; showing matches found so far.'
                : 'Search stopped before any match was found.',
          }
        : previous,
    );
  }, []);

  useEffect(
    () => () => {
      if (scrollFrameRef.current !== null) cancelAnimationFrame(scrollFrameRef.current);
      if (mountFrameRef.current !== null) cancelAnimationFrame(mountFrameRef.current);
      if (searchTokenRef.current) searchTokenRef.current.cancelled = true;
    },
    [],
  );

  const hitsByPage = useMemo(() => {
    const map = new Map<number, PdfFindHit[]>();
    for (const hit of find.hits) {
      const list = map.get(hit.page);
      if (list) list.push(hit);
      else map.set(hit.page, [hit]);
    }
    return map;
  }, [find.hits]);

  const visiblePages = useMemo(() => {
    const pages = new Set(mounted);
    if (session) pages.add(Math.min(Math.max(1, currentPage), session.numPages));
    return pages;
  }, [mounted, currentPage, session]);

  function submitPage(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const parsed = Number.parseInt(pageDraft, 10);
    if (!Number.isFinite(parsed)) {
      setPageDraft(String(currentPage));
      return;
    }
    jumpToPage(parsed);
  }

  function submitFind(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    void startSearch(findText);
  }

  function changeZoom(event: ChangeEvent<HTMLSelectElement>) {
    const value = event.target.value;
    const choice = ZOOM_CHOICES.find(option => option.value === value);
    if (choice) setZoom(choice.value);
  }

  function stepMatch(delta: number) {
    if (find.hits.length === 0) return;
    const next = (find.active + delta + find.hits.length) % find.hits.length;
    const hit = find.hits[next];
    setFind(previous => ({ ...previous, active: next, message: null }));
    jumpToPage(hit.page);
  }

  const matchLabel =
    find.status === 'searching'
      ? `${find.hits.length}`
      : find.status === 'ready'
        ? find.hits.length === 0
          ? '0'
          : `${find.active + 1} / ${find.hits.length}`
        : '—';

  const statusTone =
    loadError || find.status === 'failed' || pageErrors.size > 0 ? 'error' : undefined;

  const statusText = loadError
    ? `The compiled PDF could not be opened: ${loadError}`
    : loading
      ? 'Opening the compiled PDF…'
      : find.status === 'searching'
        ? `Searching page ${Math.max(1, find.progress)} of ${totalPages}…`
        : find.status === 'ready'
          ? find.hits.length === 0
            ? `No matches for “${find.query}”.`
            : `Match ${find.active + 1} of ${find.hits.length}.${find.message ? ` ${find.message}` : ''}`
          : find.status === 'failed'
            ? `Search failed: ${find.message ?? 'unknown error'}`
            : pageErrors.size > 0
              ? `${pageErrors.size} page${pageErrors.size === 1 ? '' : 's'} could not be displayed.`
              : notice;

  if (!artifact) {
    return (
      <section className="pdf-viewer" aria-label="PDF reader">
        <div className="pdf-viewer-message">
          <h2>No PDF open</h2>
          <p>Choose a PDF from the project folder to read it here.</p>
        </div>
      </section>
    );
  }

  return (
    <section className="pdf-viewer" aria-label="PDF reader">
      <div className="pdf-viewer-tools">
        <div className="pdf-viewer-group" role="group" aria-label="Page navigation">
          <button
            type="button"
            onClick={() => jumpToPage(currentPage - 1)}
            disabled={!ready || currentPage <= 1}
          >
            Previous
          </button>
          <form onSubmit={submitPage}>
            <label>
              Page
              <input
                ref={pageInputRef}
                type="number"
                inputMode="numeric"
                min={1}
                max={Math.max(1, totalPages)}
                value={pageDraft}
                onChange={event => setPageDraft(event.target.value)}
                disabled={!ready}
                aria-label={totalPages ? `Page number, 1 to ${totalPages}` : 'Page number'}
              />
            </label>
            <span className="pdf-viewer-match-count">of {totalPages || '—'}</span>
          </form>
          <button
            type="button"
            onClick={() => jumpToPage(currentPage + 1)}
            disabled={!ready || currentPage >= totalPages}
          >
            Next
          </button>
        </div>

        <label>
          Zoom
          <select value={zoom} onChange={changeZoom} disabled={!ready} aria-label="Zoom">
            {ZOOM_CHOICES.map(choice => (
              <option key={choice.value} value={choice.value}>
                {choice.label}
              </option>
            ))}
          </select>
        </label>

        <form className="pdf-viewer-group" role="search" aria-label="Find in PDF" onSubmit={submitFind}>
          <input
            type="search"
            value={findText}
            onChange={event => setFindText(event.target.value)}
            placeholder="Find in PDF"
            aria-label="Find text in the PDF"
            disabled={!ready}
          />
          <button type="submit" disabled={!ready || findText.trim().length === 0}>
            Find
          </button>
          <button
            type="button"
            onClick={() => stepMatch(-1)}
            disabled={find.hits.length === 0}
            aria-label="Previous match"
          >
            Previous
          </button>
          <button
            type="button"
            onClick={() => stepMatch(1)}
            disabled={find.hits.length === 0}
            aria-label="Next match"
          >
            Next
          </button>
          <button type="button" onClick={cancelSearch} disabled={find.status !== 'searching'}>
            Stop
          </button>
          <span className="pdf-viewer-match-count" aria-hidden="true">
            {matchLabel}
          </span>
        </form>

        {onSaveCopy && (
          <div className="pdf-viewer-actions">
            <button type="button" onClick={onSaveCopy}>
              Save a copy…
            </button>
          </div>
        )}
      </div>

      <p className="pdf-viewer-meta">
        <span className="pdf-viewer-provenance">
          {artifact.configuration && (
            <span className="pdf-viewer-source" title={artifact.configuration}>
              {artifact.configuration}
            </span>
          )}
          <span>
            {artifact.sourceRevision === null
              ? 'Source revision unknown'
              : `Source revision ${artifact.sourceRevision}`}
          </span>
          {artifact.stale && (
            <span
              className="pdf-viewer-stale"
              title="This PDF is not the output of the current build; the source may have changed since it was produced."
            >
              Not from the current build
            </span>
          )}
        </span>
        <span className="pdf-viewer-status" role="status" aria-live="polite" data-tone={statusTone}>
          {statusText}
        </span>
      </p>

      <div
        className="pdf-viewer-scroll"
        ref={scrollRef}
        onScroll={handleScroll}
        tabIndex={0}
        role="region"
        aria-label="PDF pages"
        aria-busy={loading}
      >
        {!session && (
          <div className="pdf-viewer-message" data-tone={loadError ? 'error' : undefined}>
            {loadError ? (
              <>
                <h2>The compiled PDF could not be opened</h2>
                <p className="error-detail">{loadError}</p>
              </>
            ) : (
              <>
                <h2>Opening the compiled PDF</h2>
                <p>Reading the provided PDF bytes and preparing the first page.</p>
              </>
            )}
          </div>
        )}
        {session && (
          <div className="pdf-viewer-pages" ref={pagesRef}>
            {Array.from({ length: session.numPages }, (_, offset) => {
              const pageNumber = offset + 1;
              const unit = dims.get(pageNumber) ?? session.unit;
              const size = pageCssSize(unit, scale);
              const pageHits = hitsByPage.get(pageNumber) ?? EMPTY_HITS;
              return (
                <div
                  key={pageNumber}
                  ref={shellCallback(pageNumber)}
                  className="pdf-page-shell"
                  data-pdf-page={pageNumber}
                  data-failed={pageErrors.has(pageNumber) ? 'true' : undefined}
                  role="group"
                  aria-label={`Page ${pageNumber} of ${session.numPages}`}
                  style={{ width: `${size.width}px`, height: `${size.height}px` }}
                >
                  {visiblePages.has(pageNumber) ? (
                    <PdfPage
                      host={session.host}
                      pageNumber={pageNumber}
                      scale={scale}
                      unit={unit}
                      hits={pageHits}
                      activeHit={find.active}
                    />
                  ) : (
                    <span className="pdf-page-number" aria-hidden="true">
                      {pageNumber}
                    </span>
                  )}
                </div>
              );
            })}
            {selection && (onNavigateSource || onEdit) && (
              <div
                className="pdf-selection-actions"
                style={{ left: `${selection.left}px`, top: `${selection.top}px` }}
              >
                {onNavigateSource && (
                  <button type="button" onClick={() => onNavigateSource(selection.selection)}>
                    Go to source
                  </button>
                )}
                {onEdit && (
                  <button type="button" onClick={() => onEdit(selection.selection)}>
                    Edit selection
                  </button>
                )}
              </div>
            )}
          </div>
        )}
      </div>
    </section>
  );
}
