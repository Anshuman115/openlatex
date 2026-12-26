import { useCallback, useEffect, useRef, useState } from 'react';
import type { CSSProperties } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { AboutDialog } from './AboutDialog';
import { SourceEditor } from './SourceEditor';
import { VisualEditor } from './VisualEditor';
import { HistoryPanel } from './HistoryPanel';
import { PdfViewer } from './PdfViewer';
import type { PdfArtifact } from './PdfViewer';
import type { CompletionItem, DocumentView, NodeReplacement, ProjectSettings, SaveState, SelectedProject, SessionInfo, SnapshotFile, SourceChange, SourceEditorHandle, SourceRange, VisualFormatRequest } from './editor';
import './workspace.css';

const errorMessage = (cause: unknown) => typeof cause === 'string' ? cause : cause instanceof Error ? cause.message : 'The project operation failed.';
const textExtensions: Record<string, true> = { tex: true, bib: true, sty: true, cls: true, bst: true, txt: true, md: true, csv: true, tsv: true };
const emptySave: SaveState = { visibleRevision: 0, acceptedRevision: 0, durableRevision: 0, checkpoint: 0, saving: false, error: null, canUndo: false, canRedo: false };

export function App() {
  const [project, setProject] = useState<SelectedProject | null>(null);
  const [candidate, setCandidate] = useState<SelectedProject | null>(null);
  const [info, setInfo] = useState<SessionInfo | null>(null);
  const [document, setDocument] = useState<DocumentView | null>(null);
  const [save, setSave] = useState<SaveState>(emptySave);
  const [mode, setMode] = useState<'source' | 'visual'>('source');
  const [tabs, setTabs] = useState<string[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState('Open a local project folder to begin.');
  const [busy, setBusy] = useState(false);
  const [pendingEdits, setPendingEdits] = useState(0);
  const [sourceFailed, setSourceFailed] = useState(false);
  const [confirmReload, setConfirmReload] = useState(false);
  const [aboutOpen, setAboutOpen] = useState(false);
  const [historyOpen, setHistoryOpen] = useState(false);
  const [navigatorOpen, setNavigatorOpen] = useState(true);
  const [outlineOpen, setOutlineOpen] = useState(true);
  const [focus, setFocus] = useState<'both' | 'editor' | 'pdf'>('both');
  const [split, setSplit] = useState(() => Number(localStorage.getItem('openlatex.split') ?? 50));
  const [fileFilter, setFileFilter] = useState('');
  const [rootFile, setRootFile] = useState('');
  const [engine, setEngine] = useState<ProjectSettings['engine']>('pdflatex');
  const [actor, setActor] = useState(() => localStorage.getItem('openlatex.author') ?? '');
  const [pdf, setPdf] = useState<PdfArtifact | null>(null);
  const [pdfFile, setPdfFile] = useState('');
  const [lineNumber, setLineNumber] = useState('');
  const aboutButton = useRef<HTMLButtonElement>(null);
  const sourceEditor = useRef<SourceEditorHandle>(null);
  const projectRef = useRef(project);
  const documentRef = useRef(document);
  const accepted = useRef(0);
  const queue = useRef<Promise<void>>(Promise.resolve());
  const queuedCount = useRef(0);
  const failed = useRef(false);
  const saveTimer = useRef<number | undefined>(undefined);
  const projectionTimer = useRef<number | undefined>(undefined);
  const closing = useRef(false);
  const mounted = useRef(true);
  projectRef.current = project;
  documentRef.current = document;

  function acceptState(state: SaveState) {
    accepted.current = state.acceptedRevision;
    setSave(state);
  }

  function acceptDocument(next: DocumentView) {
    documentRef.current = next;
    setDocument(next);
    acceptState(next.state);
  }

  function watchDurability(token: string) {
    window.clearTimeout(saveTimer.current);
    saveTimer.current = window.setTimeout(() => {
      if (projectRef.current?.token !== token || !mounted.current) return;
      void invoke<SaveState>('session_state', { token }).then(state => {
        if (projectRef.current?.token !== token || !mounted.current) return;
        if (queuedCount.current === 0) acceptState(state);
        if (state.error) { setError(state.error); return; }
        if (state.durableRevision < state.acceptedRevision || state.saving) watchDurability(token);
      }).catch(cause => { if (mounted.current) setError(errorMessage(cause)); });
    }, 1100);
  }

  function refreshProjection(token: string, fileId: string) {
    window.clearTimeout(projectionTimer.current);
    projectionTimer.current = window.setTimeout(() => {
      if (projectRef.current?.token !== token || documentRef.current?.fileId !== fileId || queuedCount.current || failed.current) return;
      void invoke<DocumentView>('document_snapshot', { token, fileId }).then(next => {
        if (projectRef.current?.token === token && documentRef.current?.fileId === fileId && next.projection.revision === accepted.current && queuedCount.current === 0 && !failed.current) acceptDocument(next);
      }).catch(cause => setError(errorMessage(cause)));
    }, 400);
  }

  function changeSource(change: SourceChange) {
    const selected = projectRef.current;
    const current = documentRef.current;
    if (!selected || !current || failed.current) return;
    queuedCount.current += 1; setPendingEdits(queuedCount.current);
    setSave(previous => ({ ...previous, visibleRevision: previous.visibleRevision + 1 }));
    queue.current = queue.current.then(async () => {
      if (failed.current) return;
      try {
        const state = await invoke<SaveState>('source_edit', { token: selected.token, edit: { fileId: current.fileId, expectedRevision: accepted.current, from: change.from, to: change.to, replacement: change.replacement, group: change.group } });
        acceptState(state); watchDurability(selected.token);
      } catch (cause) {
        failed.current = true; setSourceFailed(true); setError(errorMessage(cause));
      }
    }).finally(() => {
      queuedCount.current -= 1; setPendingEdits(queuedCount.current);
      if (!queuedCount.current && !failed.current) refreshProjection(selected.token, current.fileId);
    });
  }

  async function settle() {
    await queue.current;
    if (failed.current) throw new Error('Some displayed source was not accepted. Copy the unsaved source before reloading the accepted version.');
  }

  async function saveProject() {
    const selected = projectRef.current;
    if (!selected) return;
    await settle();
    const state = await invoke<SaveState>('save_project', { token: selected.token });
    acceptState(state);
    setNotice(`Project saved in its ordinary folder. History version ${state.checkpoint}.`);
  }

  const requestClose = useCallback(async () => {
    if (closing.current) return;
    closing.current = true;
    try {
      await queue.current;
      if (failed.current) throw new Error('The window remains open because displayed source was not accepted. Copy the unsaved source, then reload or resolve the save error.');
      await invoke('finish_close', { token: projectRef.current?.token ?? null });
    } catch (cause) { setError(errorMessage(cause)); closing.current = false; }
  }, []);

  useEffect(() => {
    mounted.current = true;
    const listeners = [
      listen('close-requested', () => { void requestClose(); }),
      listen<{ token: string; state: SaveState }>('session-changed', event => {
        if (projectRef.current?.token !== event.payload.token || queuedCount.current || failed.current) return;
        if (event.payload.state.acceptedRevision <= accepted.current) return;
        const fileId = documentRef.current?.fileId;
        acceptState(event.payload.state);
        if (fileId) void invoke<DocumentView>('document_snapshot', { token: event.payload.token, fileId }).then(next => {
          if (!queuedCount.current && !failed.current && projectRef.current?.token === event.payload.token) acceptDocument(next);
        }).catch(cause => setError(errorMessage(cause)));
      }),
    ];
    void Promise.all(listeners).catch(cause => setError(errorMessage(cause)));
    return () => {
      mounted.current = false;
      window.clearTimeout(saveTimer.current);
      window.clearTimeout(projectionTimer.current);
      for (const listener of listeners) void listener.then(unlisten => unlisten());
    };
  }, [requestClose]);

  async function openFolder() {
    if (busy) return;
    setBusy(true); setError(null);
    try {
      if (projectRef.current) await saveProject();
      const selected = await invoke<SelectedProject | null>('choose_project');
      if (!selected) { setNotice('Folder selection cancelled. The current project is unchanged.'); return; }
      const preferred = selected.rootCandidates.find(path => path === 'main.tex') ?? (selected.rootCandidates.length === 1 ? selected.rootCandidates[0] : '');
      setRootFile(preferred); setCandidate(selected);
      setNotice(selected.hasHistory ? 'Open the existing portable project history.' : 'Choose the main file and local author before enabling editing history.');
    } catch (cause) { setError(errorMessage(cause)); }
    finally { setBusy(false); }
  }

  async function activateProject() {
    if (!candidate) return;
    setBusy(true); setError(null);
    try {
      const next = await invoke<SessionInfo>('activate_project', { token: candidate.token, settings: { rootFile, engine, runtime: 'unconfigured' }, actor });
      if (projectRef.current) await invoke('close_project', { token: projectRef.current.token });
      projectRef.current = candidate; setProject(candidate); setCandidate(null); setInfo(next);
      accepted.current = next.state.acceptedRevision; setSave(next.state);
      failed.current = false; setSourceFailed(false); setTabs([]); setDocument(null); documentRef.current = null;
      setPdf(null); setPdfFile(''); setHistoryOpen(false); localStorage.setItem('openlatex.author', actor);
      const first = next.files.find(file => file.path === next.settings.rootFile);
      if (first) await selectFile(first, candidate);
      const built = next.files.find(file => file.path === next.settings.rootFile.replace(/\.tex$/, '.pdf'));
      if (built) await openPdf(built, candidate);
      setNotice('Editing history is active. Files remain in the selected folder.');
    } catch (cause) { setError(errorMessage(cause)); }
    finally { setBusy(false); }
  }

  async function selectFile(file: SnapshotFile, selected = projectRef.current) {
    if (!selected) return;
    await settle();
    const extension = file.path.split('.').pop()?.toLowerCase() ?? '';
    if (extension === 'pdf') { await openPdf(file, selected); return; }
    if (!textExtensions[extension]) { setNotice(`${file.path} is a project asset. It remains in source history and source exports.`); return; }
    const next = await invoke<DocumentView>('read_document', { token: selected.token, fileId: file.id });
    acceptDocument(next); setTabs(previous => previous.includes(file.id) ? previous : [...previous, file.id]);
  }

  async function switchMode(next: 'source' | 'visual') {
    if (next === mode || !documentRef.current || !projectRef.current) return;
    await settle();
    const fresh = await invoke<DocumentView>('document_snapshot', { token: projectRef.current.token, fileId: documentRef.current.fileId });
    acceptDocument(fresh); setMode(next);
  }

  async function undo(redo: boolean) {
    const selected = projectRef.current; const current = documentRef.current;
    if (!selected || !current) return;
    await settle();
    const next = await invoke<DocumentView>('edit_history', { token: selected.token, fileId: current.fileId, expectedRevision: accepted.current, redo });
    acceptDocument(next); watchDurability(selected.token); setNotice(redo ? 'Redone.' : 'Undone.');
  }

  async function replaceVisual(replacements: NodeReplacement[], group: string) {
    const selected = projectRef.current; const current = documentRef.current;
    if (!selected || !current) throw new Error('The document is no longer open.');
    await settle();
    const next = await invoke<DocumentView>('nodes_edit', { token: selected.token, edit: { fileId: current.fileId, expectedRevision: current.projection.revision, sourceHash: current.projection.sourceHash, replacements, origin: 'visual', group } });
    acceptDocument(next); watchDurability(selected.token); return next;
  }

  async function formatVisual(request: VisualFormatRequest, group: string) {
    const selected = projectRef.current; const current = documentRef.current;
    if (!selected || !current) throw new Error('The document is no longer open.');
    await settle();
    const next = await invoke<DocumentView>('format_visual', { token: selected.token, edit: { fileId: current.fileId, expectedRevision: current.projection.revision, sourceHash: current.projection.sourceHash, kind: request.kind, ranges: request.ranges, group } });
    acceptDocument(next); watchDurability(selected.token); return next;
  }

  async function sourceRoute(range: SourceRange) {
    const selected = projectRef.current; const current = documentRef.current;
    if (!selected || !current) return;
    await settle();
    setMode('source');
    const encoded = new TextEncoder().encode(current.source);
    const from = new TextDecoder().decode(encoded.subarray(0, range.start)).length;
    const to = from + new TextDecoder().decode(encoded.subarray(range.start, range.end)).length;
    requestAnimationFrame(() => sourceEditor.current?.select(from, to));
  }

  async function openPdf(file: SnapshotFile, selected = projectRef.current) {
    if (!selected) return;
    const bytes = await invoke<ArrayBuffer>('read_project_pdf', { token: selected.token, fileId: file.id });
    setPdf({ id: `${selected.token}:${file.id}:${file.object}`, bytes: new Uint8Array(bytes), sourceRevision: null, configuration: file.path, stale: true });
    setPdfFile(file.id); setNotice(`Opened ${file.path} from the project folder. It may be older than the source.`);
  }

  // A save can record files that another program added or rebuilt, such as a new PDF.
  useEffect(() => {
    const selected = projectRef.current;
    if (!selected || !info || save.checkpoint === info.state.checkpoint) return;
    void invoke<SessionInfo>('project_info', { token: selected.token }).then(async next => {
      if (projectRef.current?.token !== selected.token || !mounted.current) return;
      setInfo(next);
      const built = next.files.find(file => file.id === pdfFile);
      if (built && built.object !== info.files.find(file => file.id === pdfFile)?.object) await openPdf(built, selected);
    }).catch(cause => { if (mounted.current) setError(errorMessage(cause)); });
  }, [save.checkpoint]);

  async function savePdfCopy() {
    const selected = projectRef.current;
    if (!selected || !pdfFile) return;
    const destination = await invoke<string | null>('save_pdf_copy', { token: selected.token, fileId: pdfFile });
    setNotice(destination ? `PDF copy saved to ${destination}.` : 'Saving the PDF copy was cancelled.');
  }

  async function restoreText(fileId: string, text: string, revision: number) {
    const selected = projectRef.current;
    if (!selected || documentRef.current?.fileId !== fileId) throw new Error('Open the file in the editor before restoring its text.');
    await saveProject();
    const current = await invoke<DocumentView>('document_snapshot', { token: selected.token, fileId });
    if (current.source === text) { acceptDocument(current); setNotice(`${activeFile?.path ?? 'The file'} already matches version ${revision}.`); return; }
    await invoke<SaveState>('source_edit', { token: selected.token, edit: { fileId, expectedRevision: current.projection.revision, from: 0, to: current.source.length, replacement: text, group: `restore-${crypto.randomUUID()}` } });
    acceptDocument(await invoke<DocumentView>('document_snapshot', { token: selected.token, fileId }));
    await saveProject();
    setNotice(`Restored the text of version ${revision}. Undo brings the previous text back.`);
  }

  async function exportSource(revision: number) {
    const selected = projectRef.current;
    if (!selected) return;
    await saveProject();
    const destination = await invoke<string | null>('export_source', { token: selected.token, revision });
    setNotice(destination ? `Source ZIP saved to ${destination}. Recovery history is not included.` : 'Source export cancelled. No archive was published.');
  }

  async function nameCheckpoint(label: string) {
    const selected = projectRef.current;
    if (!selected) return;
    await settle();
    const state = await invoke<SaveState>('name_checkpoint', { token: selected.token, label });
    acceptState(state); setNotice(`Named history version ${state.checkpoint}.`);
  }

  async function reloadAccepted() {
    const selected = projectRef.current; const current = documentRef.current;
    if (!selected || !current) return;
    await queue.current;
    const next = await invoke<DocumentView>('reconcile_document', { token: selected.token, fileId: current.fileId });
    failed.current = false; setSourceFailed(false); setConfirmReload(false); setError(null); acceptDocument(next);
  }

  const activeFile = info?.files.find(file => file.id === document?.fileId);
  const outline = document?.projection.nodes.filter(node => node.kind === 'heading') ?? [];
  const completions: CompletionItem[] = document?.projection.nodes.flatMap(node => node.kind === 'label' && node.text ? [{ label: node.text, type: 'reference', detail: activeFile?.path }] : []) ?? [];
  const saved = !pendingEdits && save.visibleRevision === save.acceptedRevision && save.acceptedRevision === save.durableRevision && !save.saving && !save.error && !sourceFailed;
  const statusText = sourceFailed ? 'Displayed edits need recovery' : save.error ? 'Save failed' : pendingEdits ? 'Accepting edits…' : saved ? 'Saved locally' : 'Saving…';

  return <div className="application authoring-application">
    <header className="toolbar workspace-toolbar">
      <div className="workspace-title"><h1>OpenLaTeX</h1>{project && <span title={project.root}><bdi>{project.name}</bdi></span>}</div>
      <div className="toolbar-actions">
        {project && <><button type="button" onClick={() => void saveProject().catch(cause => setError(errorMessage(cause)))} disabled={busy || sourceFailed}>Save</button><button type="button" aria-pressed={historyOpen} onClick={() => setHistoryOpen(value => !value)}>History</button><button type="button" onClick={() => void exportSource(0).catch(cause => setError(errorMessage(cause)))} disabled={busy || sourceFailed}>Export source…</button></>}
        <button ref={aboutButton} type="button" onClick={() => setAboutOpen(true)}>About &amp; licenses</button>
        <button type="button" className={project ? undefined : 'primary'} disabled={busy} onClick={() => void openFolder()}>{busy ? 'Opening…' : 'Open folder…'}</button>
      </div>
    </header>

    {error && <section className="workspace-error" role="alert"><strong>Operation not completed</strong><p className="error-detail">{error}</p>{sourceFailed && <div className="recovery-actions"><button type="button" onClick={() => { const text = sourceEditor.current?.getText(); if (text !== undefined) void navigator.clipboard.writeText(text).then(() => setNotice('The unsaved source was copied. Keep it before reloading.')).catch(cause => setError(errorMessage(cause))); }}>Copy unsaved source</button>{confirmReload ? <><span>This replaces the displayed text. Copy it first.</span><button type="button" onClick={() => void reloadAccepted().catch(cause => setError(errorMessage(cause)))}>Replace displayed text</button><button type="button" onClick={() => setConfirmReload(false)}>Keep displayed text</button></> : <button type="button" onClick={() => setConfirmReload(true)}>Reload accepted version…</button>}</div>}<button type="button" className="dismiss-error" onClick={() => setError(null)} aria-label="Dismiss error">Dismiss</button></section>}

    {candidate ? <main className="project-setup"><section aria-labelledby="setup-title"><h2 id="setup-title">{candidate.hasHistory ? 'Open portable project' : 'Enable local editing history'}</h2><p><bdi className="path">{candidate.root}</bdi></p><p>{candidate.hasHistory ? 'The project’s recorded source, settings, and history will open together.' : 'Source files stay in this folder. A hidden .openlatex folder will store local recovery history, including earlier and deleted content. It is not a separate-device backup.'}</p>
      <form onSubmit={event => { event.preventDefault(); void activateProject(); }}>
        {!candidate.hasHistory && <><label>Main TeX file<select required value={rootFile} onChange={event => setRootFile(event.target.value)}><option value="">Choose the document root</option>{candidate.rootCandidates.map(path => <option key={path} value={path}>{path}</option>)}</select></label><label>Engine<select value={engine} onChange={event => setEngine(event.target.value as ProjectSettings['engine'])}><option value="pdflatex">pdfLaTeX</option><option value="xelatex">XeLaTeX</option><option value="lualatex">LuaLaTeX</option></select></label><p className="secondary">The engine is recorded with the project. This version does not compile.</p></>}
        <label>Local author name<input value={actor} onChange={event => setActor(event.target.value)} required maxLength={128} autoComplete="name" /></label><p className="secondary">This name is stored with local revisions, not an account. No sign-in or network service is used.</p>
        <div className="setup-actions"><button type="submit" className="primary" disabled={busy || (!candidate.hasHistory && !rootFile)}>{candidate.hasHistory ? 'Open project' : 'Enable history and edit'}</button><button type="button" onClick={() => { const token = candidate.token; setCandidate(null); void invoke('close_project', { token }).catch(cause => setError(errorMessage(cause))); }}>Cancel</button></div>
      </form></section></main> : !project ? <main className="home-surface"><section><h2>Your source, in your folder.</h2><p>Open an ordinary LaTeX project to edit its source and document view with portable local history.</p><button className="primary" type="button" disabled={busy} onClick={() => void openFolder()}>Open project folder…</button><p className="secondary">Alpha version. It edits source and shows PDFs that are already in the folder. It does not compile LaTeX yet.</p></section></main> : <main className="authoring-main">
      <div className="workspace-controls"><div><button type="button" aria-pressed={navigatorOpen} onClick={() => setNavigatorOpen(value => !value)}>Files</button><button type="button" aria-pressed={outlineOpen} onClick={() => setOutlineOpen(value => !value)}>Outline</button></div><div><button type="button" disabled={!save.canUndo || sourceFailed} onClick={() => void undo(false).catch(cause => setError(errorMessage(cause)))}>Undo</button><button type="button" disabled={!save.canRedo || sourceFailed} onClick={() => void undo(true).catch(cause => setError(errorMessage(cause)))}>Redo</button></div><label>View<select aria-label="Workspace focus" value={focus} onChange={event => setFocus(event.target.value as typeof focus)}><option value="both">Editor and PDF</option><option value="editor">Editor only</option><option value="pdf">PDF only</option></select></label></div>
      <div className="workspace-body">
        {navigatorOpen && <aside className="project-navigator" aria-label="Project files"><label className="file-filter">Find a file<input type="search" value={fileFilter} onChange={event => setFileFilter(event.target.value)} placeholder="File name or path" /></label><ul>{info?.files.filter(file => !fileFilter || file.path.toLocaleLowerCase().includes(fileFilter.toLocaleLowerCase())).map(file => <li key={file.id}><button type="button" className={file.id === document?.fileId ? 'file-entry selected' : 'file-entry'} title={file.path} aria-current={file.id === document?.fileId ? 'page' : undefined} onClick={() => void selectFile(file).catch(cause => setError(errorMessage(cause)))}><bdi>{file.path}</bdi></button></li>)}</ul>{outlineOpen && <section className="document-outline"><h2>Outline</h2><ol>{outline.map(node => <li key={node.id}><button type="button" onClick={() => void sourceRoute(node.content).catch(cause => setError(errorMessage(cause)))}>{node.text ?? 'Heading with source formatting'}</button></li>)}</ol>{!outline.length && <p className="secondary">No headings in this file.</p>}</section>}</aside>}
        <div className={`editor-pdf-split focus-${focus}`} style={{ '--editor-share': `${Math.min(75, Math.max(25, split))}%` } as CSSProperties}>
          {focus !== 'pdf' && <section className="editor-pane" aria-label="Document editing"><div className="editor-tabs" role="tablist" aria-label="Open source files">{tabs.map(id => { const file = info?.files.find(file => file.id === id); return file ? <button key={id} type="button" role="tab" aria-selected={id === document?.fileId} onClick={() => void selectFile(file).catch(cause => setError(errorMessage(cause)))}><bdi>{file.path}</bdi></button> : null; })}</div>
            <div className="editor-mode-toolbar"><div className="mode-control" role="group" aria-label="Editing mode"><button type="button" aria-pressed={mode === 'source'} onClick={() => void switchMode('source').catch(cause => setError(errorMessage(cause)))}>Source</button><button type="button" aria-pressed={mode === 'visual'} onClick={() => void switchMode('visual').catch(cause => setError(errorMessage(cause)))}>Visual</button></div>{mode === 'source' && <form className="go-to-line" onSubmit={event => { event.preventDefault(); sourceEditor.current?.goToLine(Number(lineNumber) || 1); }}><label>Line<input type="number" min={1} value={lineNumber} onChange={event => setLineNumber(event.target.value)} placeholder="1" /></label><button type="submit">Go</button></form>}</div>
            <div className="editor-content">{document ? mode === 'source' ? <SourceEditor ref={sourceEditor} document={document} completions={completions} readOnly={sourceFailed} onChange={changeSource} onUndo={redo => void undo(redo).catch(cause => setError(errorMessage(cause)))} onSave={() => void saveProject().catch(cause => setError(errorMessage(cause)))} /> : <VisualEditor document={document} readOnly={sourceFailed} onChange={replaceVisual} onFormat={formatVisual} onUndo={undo} onSave={() => void saveProject().catch(cause => setError(errorMessage(cause)))} onSource={range => void sourceRoute(range).catch(cause => setError(errorMessage(cause)))} onInclude={path => { const file = info?.files.find(file => file.path === path || file.path === `${path}.tex`); if (file) void selectFile(file).catch(cause => setError(errorMessage(cause))); else setError(`Included file ${path} is not present in this project.`); }} /> : <p className="pane-empty">Choose a source file from the navigator.</p>}</div>
          </section>}
          {focus === 'both' && <div className="pane-resizer" role="separator" tabIndex={0} aria-orientation="vertical" aria-label="Editor pane width" aria-valuemin={25} aria-valuemax={75} aria-valuenow={split} aria-valuetext={`${split}% editor width`}
            onPointerDown={event => event.currentTarget.setPointerCapture(event.pointerId)}
            onPointerMove={event => { if (!event.currentTarget.hasPointerCapture(event.pointerId)) return; const bounds = event.currentTarget.parentElement?.getBoundingClientRect(); if (bounds) setSplit(Math.round(Math.min(75, Math.max(25, (event.clientX - bounds.left) / bounds.width * 100)))); }}
            onPointerUp={event => { event.currentTarget.releasePointerCapture(event.pointerId); localStorage.setItem('openlatex.split', String(split)); }}
            onKeyDown={event => { if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(event.key)) return; event.preventDefault(); const value = event.key === 'Home' ? 25 : event.key === 'End' ? 75 : Math.min(75, Math.max(25, split + (event.key === 'ArrowRight' ? 2 : -2))); setSplit(value); localStorage.setItem('openlatex.split', String(value)); }} />}
          {focus !== 'editor' && <section className="pdf-pane" aria-label="Compiled PDF"><div className="pdf-source-toolbar"><label>Project PDF<select value={pdfFile} onChange={event => { const file = info?.files.find(file => file.id === event.target.value); if (file) void openPdf(file).catch(cause => setError(errorMessage(cause))); }}><option value="">Choose an existing PDF</option>{info?.files.filter(file => file.path.toLowerCase().endsWith('.pdf')).map(file => <option key={file.id} value={file.id}>{file.path}</option>)}</select></label>{pdf && <span className="secondary">Build revision unknown</span>}</div><PdfViewer artifact={pdf} onSaveCopy={() => void savePdfCopy().catch(cause => setError(errorMessage(cause)))} />{!pdf && <p className="runtime-note">This version does not compile LaTeX. It shows PDF files that are already in the project folder.</p>}</section>}
        </div>
        {historyOpen && <HistoryPanel token={project.token} checkpoint={save.checkpoint} activeFile={activeFile} onName={nameCheckpoint} onExport={exportSource} onRestore={restoreText} onClose={() => setHistoryOpen(false)} />}
      </div>
    </main>}
    <footer className="status-bar workspace-status"><p role="status" aria-live="polite" aria-atomic="true">{project ? statusText : notice}</p>{project && <><span>{notice}</span>{activeFile && <span className="active-path"><bdi>{activeFile.path}</bdi></span>}</>}</footer>
    {aboutOpen && <AboutDialog returnFocusRef={aboutButton} onClose={() => setAboutOpen(false)} />}
  </div>;
}
