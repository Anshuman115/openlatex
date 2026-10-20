import { useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { AboutDialog } from './AboutDialog';
import type { EntryKind, ProjectSummary } from './project';

const kindLabels: Record<EntryKind, string> = {
  file: 'File',
  directory: 'Folder',
  symlink: 'Symbolic link',
};

export function App() {
  const [project, setProject] = useState<ProjectSummary | null>(null);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [status, setStatus] = useState('No folder selected.');
  const [aboutOpen, setAboutOpen] = useState(false);
  const aboutButton = useRef<HTMLButtonElement>(null);
  const choosingFolder = useRef(false);

  async function openFolder() {
    if (choosingFolder.current) return;

    choosingFolder.current = true;
    setPending(true);
    setError(null);
    setStatus('Choose a folder in the system dialog. Larger folders may take a moment to inspect.');

    try {
      const selected = await invoke<ProjectSummary | null>('choose_project');
      if (selected !== null) {
        setProject(selected);
        setStatus(`Folder opened. ${selected.entries.length} ${selected.entries.length === 1 ? 'entry' : 'entries'} listed. No files changed.`);
      } else {
        setStatus('Folder selection cancelled. Nothing changed.');
      }
    } catch (cause: unknown) {
      setError(
        typeof cause === 'string'
          ? cause
          : cause instanceof Error
            ? cause.message
            : 'An unexpected error prevented the folder from opening.',
      );
      setStatus('Folder not opened. Nothing changed.');
    } finally {
      choosingFolder.current = false;
      setPending(false);
    }
  }

  return (
    <div className="application">
      <header className="toolbar">
        <h1>OpenLaTeX</h1>
        <div className="toolbar-actions">
          <button ref={aboutButton} type="button" onClick={() => setAboutOpen(true)}>
            About &amp; licenses
          </button>
          <button className="primary" type="button" disabled={pending} onClick={() => void openFolder()}>
            {pending ? 'Opening…' : 'Open folder…'}
          </button>
        </div>
      </header>

      <main>
        {error !== null && (
          <section className="error-message" role="alert" aria-labelledby="folder-error-title">
            <h2 id="folder-error-title">Could not open the folder</h2>
            <p className="error-detail">{error}</p>
            <p>Use Open folder to try again or choose a different folder. Your current folder has not changed.</p>
          </section>
        )}

        {project === null ? (
          <section className="empty-state" aria-labelledby="empty-title" aria-busy={pending}>
            <h2 id="empty-title">Open a project folder</h2>
            <p>Choose a local folder to see its files and subfolders.</p>
            <p className="secondary">Your files stay where they are. Opening a folder does not change them.</p>
          </section>
        ) : (
          <section className="project" aria-labelledby="project-name" aria-busy={pending}>
            <header className="project-heading">
              <div className="project-identity">
                <h2 id="project-name"><bdi>{project.name}</bdi></h2>
                <p className="location"><span className="location-label">Local folder</span><bdi className="path">{project.root}</bdi></p>
              </div>
              <p className="entry-count">{project.entries.length.toLocaleString()} {project.entries.length === 1 ? 'entry' : 'entries'}</p>
            </header>

            {project.entries.length === 0 ? (
              <div className="folder-empty">
                <h3>No entries to show</h3>
                <p>This folder is empty apart from any excluded metadata.</p>
              </div>
            ) : (
              <div className="file-list" role="region" aria-label="Folder contents" tabIndex={0}>
                <table>
                  <caption className="visually-hidden">Files and folders, with paths relative to the selected folder</caption>
                  <thead>
                    <tr><th scope="col">Relative path</th><th scope="col">Kind</th></tr>
                  </thead>
                  <tbody>
                    {project.entries.map((entry) => (
                      <tr key={entry.path}>
                        <td><bdi className="path">{entry.path}</bdi></td>
                        <td className="entry-kind">{kindLabels[entry.kind]}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
            <p className="listing-note">The list excludes .git and .openlatex metadata. Symbolic links are listed without following their targets.</p>
          </section>
        )}
      </main>

      <footer className="status-bar">
        <p role="status" aria-live="polite" aria-atomic="true">{status}</p>
      </footer>

      {aboutOpen && <AboutDialog returnFocusRef={aboutButton} onClose={() => setAboutOpen(false)} />}
    </div>
  );
}
