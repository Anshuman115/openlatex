import type { ProjectSummary } from './project';

export interface SelectedProject extends ProjectSummary {
  token: string;
  hasHistory: boolean;
  rootCandidates: string[];
}

export interface ProjectSettings {
  rootFile: string;
  engine: 'pdflatex' | 'xelatex' | 'lualatex';
  runtime: string;
}

export interface SnapshotFile { id: string; path: string; object: string; mode: number }
export interface SaveState {
  visibleRevision: number;
  acceptedRevision: number;
  durableRevision: number;
  checkpoint: number;
  saving: boolean;
  error: string | null;
  canUndo: boolean;
  canRedo: boolean;
}
export interface SessionInfo { files: SnapshotFile[]; settings: ProjectSettings; state: SaveState }
export interface SourceRange { start: number; end: number }
export type NodeKind = 'prose' | 'heading' | 'emphasis' | 'strong' | 'list_item' | 'inline_math' | 'display_math' | 'table_cell' | 'figure' | 'caption' | 'citation' | 'reference' | 'label' | 'include' | 'protected';
export interface SourceNode {
  id: number;
  kind: NodeKind;
  source: SourceRange;
  content: SourceRange;
  editable: boolean;
  text: string | null;
}
export interface Projection {
  revision: number;
  sourceHash: number[];
  nodes: SourceNode[];
  tokens: { kind: string; span: SourceRange }[];
}
export interface DocumentView { fileId: string; source: string; projection: Projection; state: SaveState }
export interface SourceChange { from: number; to: number; replacement: string; group: string }
export interface NodeReplacement { nodeId: number; replacement: string }
export interface CompletionItem { label: string; detail?: string; type?: string }
export interface SourceEditorHandle {
  focus(): void;
  select(from: number, to?: number): void;
  replaceSelection(text: string): void;
  goToLine(line: number): void;
  getText(): string;
}
export interface SourceEditorProps {
  document: DocumentView;
  readOnly?: boolean;
  completions?: CompletionItem[];
  onChange(change: SourceChange): void;
  onUndo(redo: boolean): void;
  onSave(): void;
  onSelection?(from: number, to: number): void;
}
export interface VisualEditorProps {
  document: DocumentView;
  readOnly?: boolean;
  onChange(replacements: NodeReplacement[], group: string): Promise<DocumentView>;
  onFormat?(request: VisualFormatRequest, group: string): Promise<DocumentView>;
  onUndo(redo: boolean): Promise<void>;
  onSave(): void;
  onSource(range: SourceRange): void;
  onInclude?(path: string): void;
}

export interface VisualFormatRequest {
  kind: 'strong' | 'emphasis';
  ranges: { nodeId: number; from: number; to: number }[];
}
