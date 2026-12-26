import { useEffect, useRef, useState } from 'react';
import type { RefObject } from 'react';
import licenseUrl from '../../../LICENSE?url';
import thirdPartyUrl from '../../../THIRD_PARTY_NOTICES.txt?url';
import editorNoticesUrl from '../EDITOR_THIRD_PARTY_NOTICES.txt?url';

type NoticesState =
  | { status: 'loading' }
  | { status: 'error' }
  | { status: 'ready'; license: string; thirdParty: string; editors: string };

interface AboutDialogProps {
  returnFocusRef: RefObject<HTMLButtonElement | null>;
  onClose: () => void;
}

async function readLocalNotice(url: string): Promise<string> {
  const response = await fetch(url);
  if (!response.ok) throw new Error('The bundled license document could not be read.');
  return response.text();
}

export function AboutDialog({ returnFocusRef, onClose }: AboutDialogProps) {
  const dialog = useRef<HTMLDialogElement>(null);
  const closeButton = useRef<HTMLButtonElement>(null);
  const [notices, setNotices] = useState<NoticesState>({ status: 'loading' });
  const [loadAttempt, setLoadAttempt] = useState(0);

  useEffect(() => {
    const element = dialog.current;
    if (!element) return;

    element.showModal();
    closeButton.current?.focus();
    return () => {
      element.close();
      returnFocusRef.current?.focus();
    };
  }, [returnFocusRef]);

  useEffect(() => {
    let active = true;
    setNotices({ status: 'loading' });

    void Promise.all([
      readLocalNotice(licenseUrl),
      readLocalNotice(thirdPartyUrl),
      readLocalNotice(editorNoticesUrl),
    ]).then(
      ([license, thirdParty, editors]) => {
        if (active) setNotices({ status: 'ready', license, thirdParty, editors });
      },
      () => {
        if (active) setNotices({ status: 'error' });
      },
    );

    return () => { active = false; };
  }, [loadAttempt]);

  return (
    <dialog
      ref={dialog}
      className="about-dialog"
      aria-labelledby="about-title"
      aria-describedby="about-description"
      onCancel={(event) => { event.preventDefault(); onClose(); }}
    >
      <header className="dialog-heading">
        <h2 id="about-title">About OpenLaTeX &amp; licenses</h2>
        <button ref={closeButton} type="button" onClick={onClose}>Close</button>
      </header>
      <div className="dialog-content" tabIndex={0} role="region" aria-label="About and license documents">
        <p id="about-description">OpenLaTeX is free software. Original application code is licensed under the GNU Affero General Public License, version 3 only (AGPL-3.0-only).</p>
        <p>Copyright © 2026 OpenLaTeX contributors.</p>
        <p>You may use, modify, and redistribute it under that license. Redistribution requires preserving applicable notices, providing the license, and making Corresponding Source available as required. Modified network-interactive versions must offer their users the Corresponding Source as specified by the license.</p>
        <p><strong>No warranty.</strong> This software is provided without warranty, including the implied warranties of merchantability or fitness for a particular purpose, to the extent permitted by law. The full license below governs.</p>
        <p>Third-party components retain their own licenses and notices. The complete documents below are bundled locally; viewing them does not contact an external service.</p>

        {notices.status === 'loading' && <p role="status">Loading local license documents…</p>}
        {notices.status === 'error' && (
          <div className="notice-error">
            <p role="alert">The local license documents could not be loaded. Try loading them again.</p>
            <button type="button" onClick={() => setLoadAttempt((attempt) => attempt + 1)}>Reload license documents</button>
          </div>
        )}
        {notices.status === 'ready' && (
          <div className="license-documents">
            <details>
              <summary>Application license: LICENSE</summary>
              <pre className="license-text">{notices.license}</pre>
            </details>
            <details>
              <summary>Third-party licenses: THIRD_PARTY_NOTICES.txt</summary>
              <pre className="license-text">{notices.thirdParty}</pre>
            </details>
            <details>
              <summary>Editor and PDF component licenses: EDITOR_THIRD_PARTY_NOTICES.txt</summary>
              <pre className="license-text">{notices.editors}</pre>
            </details>
          </div>
        )}
      </div>
    </dialog>
  );
}
