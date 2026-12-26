<p align="center"><img src="apps/desktop/src-tauri/icons/icon.png" width="96" alt=""></p>
<h1 align="center">OpenLaTeX</h1>
<p align="center">A LaTeX editor for macOS that works on your own folders and keeps their history.</p>
<p align="center">
  <a href="https://github.com/Anshuman115/openlatex/releases"><b>Download the alpha for Apple silicon Macs</b></a>
</p>

Open a folder that holds a LaTeX project. Edit the source, read the PDF beside it, and go back to any saved version. The files stay where they are, as ordinary files. There is no account and no server.

**This is an alpha. It does not compile LaTeX.** It shows PDFs that are already in the folder. See [known limits](#known-limits).

![Source editor with the outline on the left and the project PDF on the right](docs/source.webp)

![History panel with a named version and the older text of the open file](docs/history.webp)

The screenshots show an invented sample project. Its PDF was made with a separate TeX program.

## What it does

- **Source editor.** Highlighting, completion, folding, search and replace, line numbers and tabs. It saves by itself about two seconds after a change.
- **Visual editor.** Headings, paragraphs, bold, italic, lists, table cells, captions and formulas as a page you can type in. It changes only the text you touch. Anything it does not understand stays locked, with a way to the source.
- **One undo.** Source and Visual share the same undo and redo.
- **PDF reader.** Page navigation, zoom, search and saving a copy.
- **History.** Every save is a version. Name one, filter the list, see which files changed, read the old text, and restore the text of the open file.
- **Source ZIP.** Export the current or an older version without its history or the built PDF. Save it outside the project folder.

![The same file in the Visual editor](docs/visual.webp)

## Install

You need a Mac with Apple silicon.

1. Download `OpenLaTeX-0.1.0-alpha.1-macos-arm64.zip` from the [release page](https://github.com/Anshuman115/openlatex/releases) and unpack it.
2. Move `OpenLaTeX.app` to Applications.
3. Open it. macOS blocks it, because the app is not signed by a registered developer and not notarized.
4. Go to System Settings, Privacy & Security, scroll down and choose Open Anyway.

To check the download, compare `shasum -a 256` of the ZIP with `SHA256SUMS.txt` on the same page.

Try it on a copy of a project first.

## How it works

```mermaid
flowchart LR
  subgraph app["OpenLaTeX.app"]
    ui["Interface<br/>React, CodeMirror, ProseMirror, PDF.js"]
    commands["Tauri commands<br/>one access token per open folder"]
    session["Editing session<br/>checks each edit, holds undo"]
    document["Document parser<br/>maps Visual edits to source"]
    history["History<br/>versions, restore, export"]
  end
  subgraph folder["Your project folder"]
    files[".tex, .bib, images, PDF"]
    meta[".openlatex/<br/>SQLite and file objects"]
  end
  ui --> commands --> session
  session --> document
  session --> history
  history --> files
  history --> meta
```

The interface never touches the disk. It asks the Rust side, which only accepts folders you picked in the macOS dialog. Each edit names the version it was made against, so a late or stale edit is refused and not applied in the wrong place.

A save first writes the new content into `.openlatex/objects`, then records the version in SQLite, then replaces the files in your folder. If the app stops half way, the next open finishes the job or reports a conflict.

```mermaid
sequenceDiagram
  participant You
  participant Session as Editing session
  participant Store as .openlatex
  participant Folder as Project files
  You->>Session: Type
  Session->>Session: Check the version, accept the edit
  Session->>Store: Write content, record the version
  Store->>Folder: Replace the changed files
  Session-->>You: Saved locally
```

If another program adds or changes other files while the project is open, the next save records them as their own version, named "External change", and then saves your edit. If it changed a text file that you have opened in the editor, the save stops and says so, and neither text is overwritten.

| Folder | What is in it |
| --- | --- |
| `apps/desktop` | The Tauri app and its interface |
| `crates/document` | LaTeX parser that keeps every byte it does not edit |
| `crates/history` | Versions, editing sessions, restore and export |
| `crates/project` | Folder reading, and an import library that has no screen yet |
| `crates/compile-worker`, `native` | Unfinished sandboxed compile service. Not part of the app |

## Privacy

- Projects stay in the folders you choose. History is in a hidden `.openlatex` folder inside each one.
- History keeps old and deleted text. Remove `.openlatex` before you share a folder if that matters, or share a source ZIP. Removing it deletes the history.
- The author name you type is stored in that history. The app remembers the name and the width of the panes.
- The app makes no network requests. It has no analytics and no update check.
- The source ZIP leaves out history, `.env` files and common key files. It cannot spot a secret written inside a document.
- History is on the same disk as the project. It is not a backup.

## Build it yourself

You need macOS, Xcode, Node 24.22.0 and Rust 1.98 or newer.

```sh
npm ci
npm run build
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
npm run tauri -- build -- --locked
open target/release/bundle/macos/OpenLaTeX.app
```

`tests/fixtures` holds sample LaTeX projects. `scripts/verify_fixtures.py` builds them with a TeX installation you provide. It is a developer tool and does not sandbox TeX, so run it only on these fixtures.

A website at `openlatex.in` is [planned, not live](docs/DEPLOY.md).

## Known limits

- **No compiling.** TeX can run commands and read files, so OpenLaTeX will run it only inside a macOS sandbox. That sandbox and the TeX files to ship with it are not finished. The app has no button that runs TeX and no way around this.
- The PDF can be older than the source. The app cannot tell.
- No jump between a place in the PDF and its source, and no editing on the PDF page.
- No new project, no file creating, renaming or deleting, and no import screen. Use Finder, then open the folder again.
- Changes made by other programs appear at the next save that changes something, or when you open the folder again. That includes a PDF you rebuild with your own TeX tool.
- If another program changes a file you have open in the editor, saving stops until you quit. There is no merge screen. Copy your new text somewhere first, then open the folder again.
- Restore works on the text of the open file. For other files, export the old version as a ZIP.
- Web links in a PDF are shown but not opened. There is no print button.
- Apple silicon only. Not notarized. No automatic updates.
- VoiceOver has not been tested.

## License

The code is [AGPL-3.0-only](LICENSE). Libraries and fonts keep their own licences: see [third-party notices](THIRD_PARTY_NOTICES.txt) and [editor and PDF notices](apps/desktop/EDITOR_THIRD_PARTY_NOTICES.txt). The app shows all of them under About & licenses.
