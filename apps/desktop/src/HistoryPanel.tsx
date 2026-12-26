import { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import type { SnapshotFile } from './editor';

interface TimelineEntry { number: number; actor: string; label: string | null; createdMillis: number; eventType: string }
interface TimelinePage { entries: TimelineEntry[]; nextCursor: number | null }
interface HistoricalFile { revision: number; id: string; path: string; object: string; mode: number }
interface HistoricalPreview { file: HistoricalFile; bytes: number[]; totalBytes: number; truncated: boolean }
interface FileVersion { path: string; object: string; size: number; mode: number }
interface RevisionComparison { from: number; to: number; files: { id: string; before: FileVersion | null; after: FileVersion | null; renamed: boolean; contentChanged: boolean; modeChanged: boolean }[]; directories: unknown[]; settings: unknown | null }
interface Props { token: string; checkpoint: number; activeFile: SnapshotFile | undefined; onName(label: string): Promise<void>; onExport(revision: number): Promise<void>; onRestore(fileId: string, text: string, revision: number): Promise<void>; onClose(): void }
const message = (error: unknown) => typeof error === 'string' ? error : error instanceof Error ? error.message : 'The history operation failed.';

export function HistoryPanel({ token, checkpoint, activeFile, onName, onExport, onRestore, onClose }: Props) {
  const [entries, setEntries] = useState<TimelineEntry[]>([]);
  const [cursor, setCursor] = useState<number | null>(null);
  const [actor, setActor] = useState('');
  const [label, setLabel] = useState('');
  const [eventType, setEventType] = useState('');
  const [fileOnly, setFileOnly] = useState(false);
  const [checkpointName, setCheckpointName] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [pending, setPending] = useState(false);
  const [selected, setSelected] = useState<number | null>(null);
  const [historical, setHistorical] = useState<{ id: string; revision: number; path: string; text: string | null; size: number; truncated: boolean } | null>(null);
  const [comparison, setComparison] = useState<RevisionComparison | null>(null);
  const request = useRef(0);

  async function load(next: number | null, reset: boolean) {
    const generation = ++request.current;
    setPending(true); setError(null);
    try {
      const page = await invoke<TimelinePage>('history_timeline', { token, query: { limit: 30, cursor: next, actor: actor || null, label: label || null, eventType: eventType || null, fileId: fileOnly ? activeFile?.id ?? null : null } });
      if (generation !== request.current) return;
      setEntries(previous => reset ? page.entries : [...previous, ...page.entries]); setCursor(page.nextCursor);
    } catch (cause) { if (generation === request.current) setError(message(cause)); }
    finally { if (generation === request.current) setPending(false); }
  }

  useEffect(() => { void load(null, true); return () => { request.current += 1; }; }, [token, checkpoint]);

  async function inspect(revision: number) {
    const generation = ++request.current;
    setPending(true); setError(null); setSelected(revision); setHistorical(null); setComparison(null);
    try {
      const difference = await invoke<RevisionComparison>('compare_revisions', { token, from: revision, to: checkpoint });
      if (generation !== request.current) return;
      setComparison(difference);
      if (activeFile) {
        try {
          const preview = await invoke<HistoricalPreview>('historical_preview', { token, revision, fileId: activeFile.id });
          if (generation !== request.current) return;
          let text: string | null = null;
          try { text = new TextDecoder('utf-8', { fatal: !preview.truncated, ignoreBOM: true }).decode(new Uint8Array(preview.bytes)); if (text.includes('\0')) text = null; } catch {}
          setHistorical({ id: preview.file.id, revision, path: preview.file.path, text, size: preview.totalBytes, truncated: preview.truncated });
        } catch (cause) { if (generation === request.current) setError(`${activeFile.path}: ${message(cause)}`); }
      }
    } catch (cause) { if (generation === request.current) setError(message(cause)); }
    finally { if (generation === request.current) setPending(false); }
  }

  return <section className="history-panel" aria-label="Project history">
    <header className="panel-heading"><h2>History</h2><button type="button" onClick={onClose}>Close history</button></header>
    <form className="history-name" onSubmit={event => { event.preventDefault(); setPending(true); setError(null); void onName(checkpointName).then(() => setCheckpointName('')).catch(cause => setError(message(cause))).finally(() => setPending(false)); }}>
      <label>Checkpoint name<input value={checkpointName} onChange={event => setCheckpointName(event.target.value)} maxLength={256} required placeholder="Before submission" /></label>
      <button type="submit" disabled={pending}>Name current version</button>
    </form>
    <form className="history-filters" onSubmit={event => { event.preventDefault(); void load(null, true); }}>
      <label>Author<input value={actor} onChange={event => setActor(event.target.value)} placeholder="All authors" /></label>
      <label>Checkpoint contains<input value={label} onChange={event => setLabel(event.target.value)} placeholder="All names" /></label>
      <label>Activity<select value={eventType} onChange={event => setEventType(event.target.value)}><option value="">All activity</option><option value="snapshot">Snapshot</option><option value="autosave">Automatic save</option><option value="save">Save</option><option value="restore">Restore</option><option value="file_switch">File switch</option><option value="close">Close</option></select></label>
      <label className="checkbox-label"><input type="checkbox" checked={fileOnly} disabled={!activeFile} onChange={event => setFileOnly(event.target.checked)} />Current file only</label>
      <button type="submit" disabled={pending}>Filter</button>
    </form>
    {error && <p className="inline-error" role="alert">{error}</p>}
    <div className="history-contents" aria-busy={pending}>
      <ol className="timeline-list">{entries.map(entry => <li key={entry.number}>
        <button type="button" className={selected === entry.number ? 'timeline-entry selected' : 'timeline-entry'} onClick={() => void inspect(entry.number)}>
          <strong>{entry.label ?? `Version ${entry.number}`}</strong><span>{entry.actor} · {entry.eventType.replaceAll('_', ' ')}</span><time dateTime={new Date(entry.createdMillis).toISOString()}>{new Date(entry.createdMillis).toLocaleString()}</time>
        </button>
      </li>)}</ol>
      {!pending && entries.length === 0 && <p className="secondary">No versions match these filters. Clearing filters does not remove history.</p>}
      {cursor !== null && <button type="button" disabled={pending} onClick={() => void load(cursor, false)}>Load earlier versions</button>}
      {selected !== null && <section className="historical-version" aria-label={`Read-only version ${selected}`}>
        <header><h3>Version {selected}, read-only</h3><button type="button" disabled={pending} onClick={() => void onExport(selected).catch(cause => setError(message(cause)))}>Export this source version…</button></header>
        {comparison && <><p>{comparison.files.length} changed {comparison.files.length === 1 ? 'file' : 'files'} compared with current version {comparison.to}.</p><ul className="revision-changes">{comparison.files.map(file => <li key={file.id}><bdi>{file.after?.path ?? file.before?.path}</bdi><span>{!file.before ? 'Added' : !file.after ? 'Deleted' : file.renamed ? `Renamed from ${file.before.path}` : file.contentChanged ? 'Content changed' : 'Permissions changed'}</span></li>)}</ul></>}
        {historical && <><h3><bdi>{historical.path}</bdi></h3>{historical.text !== null && !historical.truncated && historical.id === activeFile?.id && <button type="button" disabled={pending} onClick={() => { const text = historical.text; if (text === null) return; setPending(true); setError(null); void onRestore(historical.id, text, historical.revision).catch(cause => setError(message(cause))).finally(() => setPending(false)); }}>Restore this text</button>}{historical.truncated && <p className="secondary">Preview limited to the first 4 MiB of {historical.size.toLocaleString()} bytes. Export this source version for the complete file.</p>}{historical.text === null ? <p>Binary asset, {historical.size.toLocaleString()} bytes. Use the source-version export to recover this asset.</p> : <pre className="historical-source" tabIndex={0} aria-label="Read-only historical source">{historical.text}</pre>}</>}
      </section>}
    </div>
  </section>;
}
