// Structural declarations for the audited PDF.js browser build published at
// public/pdfjs (pdfjs-dist 6.4.299, Apache-2.0). They describe the vendored
// API surface this reader actually calls, not the full upstream library.

export interface PdfViewport {
  width: number;
  height: number;
  scale: number;
  rotation: number;
  transform: number[];
  rawDims: {
    pageWidth: number;
    pageHeight: number;
    pageX: number;
    pageY: number;
  };
  convertToViewportPoint(x: number, y: number): number[];
  convertToPdfPoint(x: number, y: number): number[];
}

export interface PdfRenderTask {
  promise: Promise<void>;
  cancel(): void;
}

export interface PdfTextItem {
  str: string;
  dir: 'ltr' | 'rtl';
  transform: number[];
  width: number;
  height: number;
  fontName: string;
  hasEOL: boolean;
}

export interface PdfMarkedContentItem {
  type: 'beginMarkedContent' | 'beginMarkedContentProps' | 'endMarkedContent';
  id?: string;
  tag?: string;
}

export type PdfTextContentItem = PdfTextItem | PdfMarkedContentItem;

export interface PdfTextContent {
  items: PdfTextContentItem[];
  styles: Record<string, { fontFamily?: string; vertical?: boolean }>;
  lang: string | null;
}

export interface PdfAnnotationData {
  subtype: string;
  rect: number[];
  url?: string;
  unsafeUrl?: string;
  dest?: string | unknown[];
  action?: string;
  contents?: string;
  title?: string;
}

export interface PdfRenderParameters {
  canvasContext: CanvasRenderingContext2D;
  viewport: PdfViewport;
  transform?: number[] | null;
  background?: string | null;
}

export interface PdfPageProxy {
  readonly pageNumber: number;
  readonly rotate: number;
  readonly view: number[];
  readonly userUnit: number;
  getViewport(params?: { scale: number; rotation?: number }): PdfViewport;
  getTextContent(params?: {
    includeMarkedContent?: boolean;
    disableNormalization?: boolean;
  }): Promise<PdfTextContent>;
  getAnnotations(params?: { intent?: 'display' | 'print' }): Promise<PdfAnnotationData[]>;
  render(params: PdfRenderParameters): PdfRenderTask;
  cleanup(resetStats?: boolean): boolean;
}

export interface PdfPageRef {
  num: number;
  gen: number;
}

export interface PdfDocumentProxy {
  readonly numPages: number;
  readonly loadingTask: PdfDocumentLoadingTask;
  getPage(pageNumber: number): Promise<PdfPageProxy>;
  getDestination(id: string): Promise<unknown[] | null>;
  getPageIndex(ref: PdfPageRef): Promise<number>;
  cachedPageNumber(ref: PdfPageRef): number | null;
}

export interface PdfDocumentLoadingTask {
  readonly promise: Promise<PdfDocumentProxy>;
  destroy(): Promise<void>;
}

export interface PdfWorkerPort {
  postMessage(message: unknown, transfer?: Transferable[]): void;
  addEventListener(
    type: 'message',
    listener: (event: MessageEvent) => void,
    options?: AddEventListenerOptions,
  ): void;
}

export interface PdfWorker {
  readonly promise: Promise<void>;
  readonly port: unknown;
  destroy(): void;
}

export interface PdfWorkerConstructor {
  new (params?: { port?: PdfWorkerPort; verbosity?: number }): PdfWorker;
}

export interface PdfTextLayer {
  render(): Promise<void>;
  cancel(): void;
  readonly textDivs: HTMLElement[];
  readonly textContentItemsStr: string[];
}

export interface PdfTextLayerConstructor {
  new (params: {
    textContentSource: PdfTextContent;
    container: HTMLElement;
    viewport: PdfViewport;
  }): PdfTextLayer;
}

export interface PdfDocumentInitParameters {
  data: Uint8Array;
  worker?: PdfWorker;
  useSystemFonts?: boolean;
  cMapUrl?: string;
  cMapPacked?: boolean;
  standardFontDataUrl?: string;
  wasmUrl?: string;
  iccUrl?: string;
  useWasm?: boolean;
  enableXfa?: boolean;
  stopAtErrors?: boolean;
}

export interface PdfJsModule {
  readonly version: string;
  readonly PDFWorker: PdfWorkerConstructor;
  readonly TextLayer: PdfTextLayerConstructor;
  getDocument(params: PdfDocumentInitParameters): PdfDocumentLoadingTask;
}
