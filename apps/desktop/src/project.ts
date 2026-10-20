export type EntryKind = 'file' | 'directory' | 'symlink';

export interface ProjectEntry {
  path: string;
  kind: EntryKind;
}

export interface ProjectSummary {
  name: string;
  root: string;
  entries: ProjectEntry[];
}
