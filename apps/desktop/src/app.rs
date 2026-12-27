//! Application state, project flow and window layout.

use crate::{
    buffer::Change,
    history_panel::{self, HistoryPanel},
    jobs::Jobs,
    pdf::Reader,
    pdf_viewer::PdfViewer,
    source_editor::{self, SourceEditor},
    theme::{self, Palette},
    visual_editor::{self, VisualEditor},
    workspace::{SelectedProject, Workspace},
};
use eframe::egui::{self, Id, Key, RichText, Ui, ViewportCommand};
use openlatex_document::NodeKind;
use openlatex_history::{
    DocumentView, EditOrigin, EditingSession, FlushReason, ProjectSettings, SaveState, SessionInfo,
    SnapshotFile,
};
use openlatex_project::inspect_project;
use std::{
    fs, io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Project access is granted per window, and this application has one.
const WINDOW: &str = "main";
const TEXT_EXTENSIONS: [&str; 9] = ["tex", "bib", "sty", "cls", "bst", "txt", "md", "csv", "tsv"];
const ENGINES: [(&str, &str); 3] = [
    ("pdflatex", "pdfLaTeX"),
    ("xelatex", "XeLaTeX"),
    ("lualatex", "LuaLaTeX"),
];
const PROJECTION_DELAY: Duration = Duration::from_millis(400);
const DURABILITY_DELAY: Duration = Duration::from_millis(1100);
const NOT_ACCEPTED: &str = "Some displayed source was not accepted. Copy the unsaved source before reloading the accepted version.";

const LICENSE: &str = include_str!("../../../LICENSE");
const NOTICES: &str = include_str!("../../../THIRD_PARTY_NOTICES.txt");

/// Author name and pane width, kept between launches.
struct Preferences {
    path: Option<PathBuf>,
    split: f32,
    author: String,
}

impl Preferences {
    fn default_path() -> Option<PathBuf> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        Some(if cfg!(target_os = "macos") {
            home.join("Library/Application Support/in.openlatex.desktop/preferences")
        } else {
            home.join(".config/openlatex/preferences")
        })
    }

    fn load(path: Option<PathBuf>) -> Self {
        let text = path
            .as_ref()
            .and_then(|path| fs::read_to_string(path).ok())
            .unwrap_or_default();
        let (split, author) = text.split_once('\n').unwrap_or(("", ""));
        Self {
            path,
            split: split.parse::<f32>().unwrap_or(50.0).clamp(25.0, 75.0),
            author: author.trim_end().to_owned(),
        }
    }

    fn store(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(path, format!("{}\n{}\n", self.split, self.author))
    }
}

/// What the worker needs to know about edits still on their way to the session.
#[derive(Default)]
struct Link {
    accepted: AtomicU64,
    failed: AtomicBool,
}

impl Link {
    fn accepted(&self) -> u64 {
        self.accepted.load(Ordering::SeqCst)
    }
    fn accept(&self, state: &SaveState) {
        self.accepted
            .store(state.accepted_revision, Ordering::SeqCst);
    }
    fn settled(&self) -> io::Result<()> {
        if self.failed.load(Ordering::SeqCst) {
            return Err(io::Error::other(NOT_ACCEPTED));
        }
        Ok(())
    }
}

struct Setup {
    project: SelectedProject,
    root_file: String,
    engine: &'static str,
}

struct Project {
    name: String,
    root: PathBuf,
    token: String,
    info: SessionInfo,
    link: Arc<Link>,
}

struct Document {
    view: DocumentView,
    editor: SourceEditor,
    visual: VisualEditor,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Both,
    Editor,
    Pdf,
}

pub struct App {
    workspace: Arc<Workspace>,
    jobs: Jobs,
    preferences: Preferences,
    setup: Option<Setup>,
    project: Option<Project>,
    document: Option<Document>,
    save: SaveState,
    tabs: Vec<String>,
    /// Source changes the session has not answered yet.
    pending: usize,
    /// Operations that will replace the displayed text. Typing waits for them.
    replacing: usize,
    failed: bool,
    confirm_reload: bool,
    busy: bool,
    error: Option<String>,
    notice: String,
    project_at: Option<Instant>,
    durability_at: Option<Instant>,
    history: Option<HistoryPanel>,
    pdf: Option<PdfViewer>,
    about: bool,
    navigator: bool,
    outline: bool,
    visual: bool,
    focus: Focus,
    file_filter: String,
    line: String,
    closing: bool,
    closed: bool,
    ctx: egui::Context,
}

fn empty_state() -> SaveState {
    SaveState {
        visible_revision: 0,
        accepted_revision: 0,
        durable_revision: 0,
        checkpoint: 0,
        saving: false,
        error: None,
        can_undo: false,
        can_redo: false,
    }
}

fn extension(path: &str) -> String {
    path.rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map_or_else(String::new, |(_, extension)| extension.to_lowercase())
}

fn random_group(prefix: &str) -> io::Result<String> {
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).map_err(io::Error::other)?;
    Ok(format!("{prefix}-{:016x}", u64::from_ne_bytes(random)))
}

impl App {
    pub fn new(ctx: &egui::Context) -> Self {
        Self::with_preferences(ctx, Preferences::default_path())
    }

    fn with_preferences(ctx: &egui::Context, path: Option<PathBuf>) -> Self {
        theme::install(ctx);
        Self {
            workspace: Arc::new(Workspace::default()),
            jobs: Jobs::start(ctx.clone()),
            preferences: Preferences::load(path),
            setup: None,
            project: None,
            document: None,
            save: empty_state(),
            tabs: Vec::new(),
            pending: 0,
            replacing: 0,
            failed: false,
            confirm_reload: false,
            busy: false,
            error: None,
            notice: "Open a local project folder to begin.".into(),
            project_at: None,
            durability_at: None,
            history: None,
            pdf: None,
            about: false,
            navigator: true,
            outline: true,
            visual: false,
            focus: Focus::Both,
            file_filter: String::new(),
            line: String::new(),
            closing: false,
            closed: false,
            ctx: ctx.clone(),
        }
    }

    // --- Work on the session ---

    /// Runs `work` after all queued edits, and `then` unless another project was opened meanwhile.
    fn request<T: Send + 'static>(
        &self,
        work: impl FnOnce(&EditingSession, &Link) -> io::Result<T> + Send + 'static,
        then: impl FnOnce(&mut Self, io::Result<T>) + Send + 'static,
    ) {
        let Some(project) = &self.project else {
            return;
        };
        let (token, link) = (project.token.clone(), Arc::clone(&project.link));
        let (workspace, reply) = (Arc::clone(&self.workspace), self.jobs.reply.clone());
        self.jobs.run(move || {
            let result = workspace
                .session(&token, WINDOW)
                .and_then(|session| work(&session, &link));
            reply.send(move |app| {
                if app.project.as_ref().is_some_and(|open| open.token == token) {
                    then(app, result);
                }
            });
        });
    }

    /// Like [`Self::request`], but refuses to run past a rejected edit and shows any error.
    fn settled<T: Send + 'static>(
        &self,
        work: impl FnOnce(&EditingSession, &Link) -> io::Result<T> + Send + 'static,
        then: impl FnOnce(&mut Self, T) + Send + 'static,
    ) {
        self.request(
            move |session, link| {
                link.settled()?;
                work(session, link)
            },
            move |app, result| match result {
                Ok(value) => then(app, value),
                Err(error) => app.fail(error),
            },
        );
    }

    /// Work whose resulting document replaces the displayed text.
    fn replace(
        &mut self,
        work: impl FnOnce(&EditingSession, &Link) -> io::Result<DocumentView> + Send + 'static,
        then: impl FnOnce(&mut Self) + Send + 'static,
    ) {
        if self.project.is_none() {
            return;
        }
        self.replacing += 1;
        self.request(
            move |session, link| {
                link.settled()?;
                let view = work(session, link)?;
                link.accept(&view.state);
                Ok(view)
            },
            move |app, result| {
                app.replacing -= 1;
                match result {
                    Ok(view) => {
                        app.accept_document(view);
                        app.durability_at = Some(Instant::now() + DURABILITY_DELAY);
                        then(app);
                    }
                    Err(error) => app.fail(error),
                }
            },
        );
    }

    fn fail(&mut self, error: impl ToString) {
        self.error = Some(error.to_string());
    }

    fn accept_state(&mut self, state: SaveState) {
        let recorded = state.checkpoint != self.save.checkpoint;
        self.save = state;
        // A save can record files that another program added or rebuilt.
        if recorded {
            self.request(
                |session, _| session.info(),
                |app, result| match result {
                    Ok(info) => {
                        let rebuilt = app.pdf.as_ref().and_then(|pdf| {
                            let same = |file: &&SnapshotFile| file.id == pdf.file;
                            let file = info.files.iter().find(same)?;
                            (file.object != pdf.object).then(|| file.clone())
                        });
                        if let Some(project) = &mut app.project {
                            project.info = info;
                        }
                        if let Some(file) = rebuilt {
                            app.open_pdf(file);
                        }
                    }
                    Err(error) => app.fail(error),
                },
            );
        }
    }

    fn accept_document(&mut self, view: DocumentView) {
        self.accept_state(view.state.clone());
        let labels = view
            .projection
            .nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Label)
            .filter_map(|node| node.text.clone().filter(|text| !text.is_empty()))
            .collect();
        match &mut self.document {
            Some(open) if open.view.file_id == view.file_id => {
                open.editor.adopt(&view.source);
                open.editor.set_references(labels);
                open.view = view;
            }
            _ => {
                let mut editor = SourceEditor::new(view.source.clone());
                editor.set_references(labels);
                self.document = Some(Document {
                    view,
                    editor,
                    visual: VisualEditor::default(),
                });
            }
        }
    }

    fn change_source(&mut self, change: Change, group: String, origin: EditOrigin) {
        let Some(document) = self.document.as_ref().filter(|_| !self.failed) else {
            return;
        };
        let id = document.view.file_id.clone();
        self.pending += 1;
        self.save.visible_revision += 1;
        self.request(
            move |session, link| {
                link.settled()?;
                session
                    .edit_grouped(
                        &id,
                        link.accepted(),
                        change.from..change.to,
                        &change.replacement,
                        &group,
                        origin,
                    )
                    .and_then(|_| session.state())
                    .inspect(|state| link.accept(state))
                    .inspect_err(|_| link.failed.store(true, Ordering::SeqCst))
            },
            |app, result| {
                app.pending -= 1;
                match result {
                    Ok(state) => {
                        app.accept_state(state);
                        let now = Instant::now();
                        app.durability_at = Some(now + DURABILITY_DELAY);
                        app.project_at = Some(now + PROJECTION_DELAY);
                    }
                    // Later queued edits fail with the general message; keep the first cause.
                    Err(error) if !app.failed => {
                        app.failed = true;
                        app.fail(error);
                    }
                    Err(_) => {}
                }
            },
        );
    }

    fn undo(&mut self, redo: bool) {
        let Some(document) = &self.document else {
            return;
        };
        let id = document.view.file_id.clone();
        self.replace(
            move |session, link| {
                if redo {
                    session.redo(link.accepted())?;
                } else {
                    session.undo(link.accepted())?;
                }
                session.document(&id)
            },
            move |app| app.notice = if redo { "Redone." } else { "Undone." }.into(),
        );
    }

    /// Saves, then continues only if the save succeeded.
    fn save_then(&mut self, then: impl FnOnce(&mut Self) + Send + 'static) {
        self.settled(
            |session, _| {
                session.flush(FlushReason::Save)?;
                session.state()
            },
            move |app, state| {
                app.notice = format!(
                    "Project saved in its ordinary folder. History version {}.",
                    state.checkpoint
                );
                app.accept_state(state);
                then(app);
            },
        );
    }

    fn reload_accepted(&mut self) {
        let Some(document) = &self.document else {
            return;
        };
        let id = document.view.file_id.clone();
        self.request(
            move |session, link| {
                let view = session.document(&id)?;
                session.reconcile_visible(view.projection.revision)?;
                let view = session.document(&id)?;
                link.accept(&view.state);
                link.failed.store(false, Ordering::SeqCst);
                Ok(view)
            },
            |app, result| match result {
                Ok(view) => {
                    app.failed = false;
                    app.confirm_reload = false;
                    app.error = None;
                    app.accept_document(view);
                }
                Err(error) => app.fail(error),
            },
        );
    }

    /// Timed refreshes: node positions after typing pauses, and whether work reached the disk.
    fn poll(&mut self) {
        let now = Instant::now();
        if self.project_at.is_some_and(|at| at <= now) && self.pending == 0 {
            self.project_at = None;
            if let Some(document) = self.document.as_ref().filter(|_| !self.failed) {
                let id = document.view.file_id.clone();
                self.request(
                    move |session, _| session.document(&id),
                    |app, result| match result {
                        Ok(view) => {
                            let current = app.project.as_ref().is_some_and(|project| {
                                project.link.accepted() == view.projection.revision
                            });
                            let shown = app
                                .document
                                .as_ref()
                                .is_some_and(|open| open.view.file_id == view.file_id);
                            if current && shown && app.pending == 0 && !app.failed {
                                app.accept_document(view);
                            }
                        }
                        Err(error) => app.fail(error),
                    },
                );
            }
        }
        if self.durability_at.is_some_and(|at| at <= now) {
            self.durability_at = None;
            self.request(
                |session, _| session.state(),
                |app, result| match result {
                    Ok(state) => {
                        let waiting =
                            state.saving || state.durable_revision < state.accepted_revision;
                        if let Some(error) = &state.error {
                            app.error = Some(error.clone());
                        } else if waiting {
                            app.durability_at = Some(Instant::now() + DURABILITY_DELAY);
                        }
                        if app.pending == 0 {
                            app.accept_state(state);
                        }
                    }
                    Err(error) => app.fail(error),
                },
            );
        }
        if let Some(next) = [self.project_at, self.durability_at]
            .into_iter()
            .flatten()
            .min()
        {
            self.ctx
                .request_repaint_after(next.saturating_duration_since(now));
        }
    }

    // --- Opening projects and files ---

    /// Shows a native dialog. It must be created on this thread, and is awaited on another.
    fn dialog(
        &self,
        choice: impl Future<Output = Option<rfd::FileHandle>> + Send + 'static,
        then: impl FnOnce(&mut Self, Option<PathBuf>) + Send + 'static,
    ) {
        let reply = self.jobs.reply.clone();
        std::thread::spawn(move || {
            let path = pollster::block_on(choice).map(|file| file.path().to_owned());
            reply.send(move |app| then(app, path));
        });
    }

    fn open_folder(&mut self) {
        if self.busy {
            return;
        }
        self.error = None;
        if self.project.is_some() {
            self.save_then(Self::pick_folder);
        } else {
            self.pick_folder();
        }
    }

    fn pick_folder(&mut self) {
        self.busy = true;
        self.dialog(rfd::AsyncFileDialog::new().pick_folder(), |app, path| {
            let Some(path) = path else {
                app.busy = false;
                app.notice = "Folder selection cancelled. The current project is unchanged.".into();
                return;
            };
            app.inspect(path);
        });
    }

    fn inspect(&mut self, root: PathBuf) {
        self.busy = true;
        let (workspace, reply) = (Arc::clone(&self.workspace), self.jobs.reply.clone());
        self.jobs.run(move || {
            let result =
                inspect_project(&root).and_then(|summary| workspace.register(summary, WINDOW));
            reply.send(move |app| {
                app.busy = false;
                match result {
                    Ok(project) => app.offer(project),
                    Err(error) => app.fail(error),
                }
            });
        });
    }

    fn offer(&mut self, project: SelectedProject) {
        let candidates = &project.root_candidates;
        let root_file = candidates
            .iter()
            .find(|path| *path == "main.tex")
            .or(candidates.first().filter(|_| candidates.len() == 1))
            .cloned()
            .unwrap_or_default();
        self.notice = if project.has_history {
            "Open the existing portable project history."
        } else {
            "Choose the main file and local author before enabling editing history."
        }
        .into();
        self.setup = Some(Setup {
            project,
            root_file,
            engine: "pdflatex",
        });
    }

    fn activate(&mut self) {
        let Some(setup) = &self.setup else {
            return;
        };
        self.busy = true;
        self.error = None;
        let token = setup.project.token.clone();
        let settings = ProjectSettings {
            root_file: setup.root_file.clone(),
            engine: setup.engine.to_owned(),
            runtime: "unconfigured".into(),
        };
        let actor = self.preferences.author.clone();
        let previous = self.project.as_ref().map(|open| open.token.clone());
        let (workspace, reply) = (Arc::clone(&self.workspace), self.jobs.reply.clone());
        self.jobs.run(move || {
            let result = workspace
                .activate(&token, WINDOW, settings, &actor)
                .and_then(|info| {
                    if let Some(previous) = previous {
                        workspace.close(&previous, WINDOW)?;
                    }
                    Ok(info)
                });
            reply.send(move |app| {
                app.busy = false;
                match result {
                    Ok(info) => app.activated(info),
                    Err(error) => app.fail(error),
                }
            });
        });
    }

    fn activated(&mut self, info: SessionInfo) {
        let Some(setup) = self.setup.take() else {
            return;
        };
        if let Err(error) = self.preferences.store() {
            self.fail(format!("The author name could not be remembered: {error}"));
        }
        let link = Arc::new(Link::default());
        link.accept(&info.state);
        self.save = info.state.clone();
        let find = |path: &str| info.files.iter().find(|file| file.path == path).cloned();
        let first = find(&info.settings.root_file);
        let stem = info.settings.root_file.trim_end_matches(".tex");
        let built = find(&format!("{stem}.pdf"));
        self.project = Some(Project {
            name: setup.project.summary.name,
            root: setup.project.summary.root,
            token: setup.project.token,
            info,
            link,
        });
        self.document = None;
        self.tabs.clear();
        self.history = None;
        self.pdf = None;
        self.failed = false;
        self.confirm_reload = false;
        (self.pending, self.replacing) = (0, 0);
        (self.project_at, self.durability_at) = (None, None);
        if let Some(file) = first {
            self.select_file(file);
        }
        if let Some(file) = built {
            self.open_pdf(file);
        }
        self.notice = "Editing history is active. Files remain in the selected folder.".into();
    }

    fn open_pdf(&mut self, file: SnapshotFile) {
        let ctx = self.ctx.clone();
        let id = file.id.clone();
        self.request(
            move |session, _| Reader::open(session.read_pdf(&id)?, &ctx).map_err(io::Error::other),
            move |app, result| match result {
                Ok(reader) => {
                    app.notice = format!(
                        "Opened {} from the project folder. It may be older than the source.",
                        file.path
                    );
                    let previous = app.pdf.take();
                    app.pdf = Some(PdfViewer::new(file.id, file.object, reader, previous));
                }
                Err(error) => app.fail(format!("{}: {error}", file.path)),
            },
        );
    }

    fn save_pdf_copy(&mut self) {
        let Some(pdf) = &self.pdf else {
            return;
        };
        let id = pdf.file.clone();
        let files = self.project.iter().flat_map(|project| &project.info.files);
        let name = files
            .into_iter()
            .find(|file| file.id == id)
            .and_then(|file| file.path.rsplit('/').next())
            .unwrap_or("document.pdf");
        let dialog = rfd::AsyncFileDialog::new()
            .set_file_name(name)
            .add_filter("PDF", &["pdf"]);
        self.dialog(dialog.save_file(), move |app, path| {
            let Some(path) = path else {
                app.notice = "Saving the PDF copy was cancelled.".into();
                return;
            };
            app.request(
                move |session, _| {
                    fs::write(&path, session.read_pdf(&id)?)?;
                    Ok(path)
                },
                |app, result| match result {
                    Ok(path) => app.notice = format!("PDF copy saved to {}.", path.display()),
                    Err(error) => app.fail(error),
                },
            );
        });
    }

    fn select_file(&mut self, file: SnapshotFile) {
        let kind = extension(&file.path);
        if kind == "pdf" {
            self.open_pdf(file);
            return;
        }
        if !TEXT_EXTENSIONS.contains(&kind.as_str()) {
            self.notice = format!(
                "{} is a project asset. It remains in source history and source exports.",
                file.path
            );
            return;
        }
        let id = file.id.clone();
        self.replace(
            move |session, _| {
                session.select_file(&id)?;
                session.document(&id)
            },
            move |app| {
                if !app.tabs.contains(&file.id) {
                    app.tabs.push(file.id);
                }
            },
        );
    }

    fn export_source(&mut self, revision: i64) {
        self.save_then(move |app| {
            let dialog = rfd::AsyncFileDialog::new()
                .set_file_name("source.zip")
                .add_filter("Source ZIP", &["zip"]);
            app.dialog(dialog.save_file(), move |app, path| {
                let Some(path) = path else {
                    app.notice = "Source export cancelled. No archive was published.".into();
                    return;
                };
                app.settled(
                    move |session, _| {
                        session.export_source_zip(revision, path.clone())?;
                        Ok(path)
                    },
                    |app, path| {
                        app.notice = format!(
                            "Source ZIP saved to {}. Recovery history is not included.",
                            path.display()
                        );
                    },
                );
            });
        });
    }

    /// Records the current text, replaces it as one undoable edit, and records the result.
    fn restore_text(&mut self, id: String, text: String, revision: i64) {
        self.replace(
            move |session, link| {
                session.flush(FlushReason::Save)?;
                let current = session.document(&id)?;
                if current.source != text {
                    let end =
                        openlatex_document::utf8_to_utf16(&current.source, current.source.len())
                            .map_err(|error| io::Error::other(error.0))?;
                    session.edit_grouped(
                        &id,
                        current.projection.revision,
                        0..end,
                        &text,
                        &random_group("restore")?,
                        EditOrigin::Source,
                    )?;
                    link.accept(&session.state()?);
                    session.flush(FlushReason::Save)?;
                }
                session.document(&id)
            },
            move |app| {
                app.notice = format!(
                    "Restored the text of version {revision}. Undo brings the previous text back."
                );
            },
        );
    }

    fn history_action(&mut self, action: history_panel::Action) {
        use history_panel::Action;
        let checkpoint = self.save.checkpoint;
        let active = self
            .active_file()
            .map(|file| (file.id.clone(), file.path.clone()));
        let Some(panel) = &mut self.history else {
            return;
        };
        panel.request += 1;
        let request = panel.request;
        // Applies an answer only while it belongs to the newest request of an open panel.
        let answer = move |app: &mut Self, apply: &mut dyn FnMut(&mut HistoryPanel)| {
            if let Some(panel) = app.history.as_mut().filter(|p| p.request == request) {
                panel.pending = false;
                apply(panel);
            }
        };
        match action {
            Action::Close => self.history = None,
            Action::Export(revision) => self.export_source(revision),
            Action::Restore {
                file,
                text,
                revision,
            } => self.restore_text(file, text, revision),
            Action::Load { query, reset } => {
                panel.pending = true;
                panel.error = None;
                self.request(
                    move |session, _| session.timeline(query),
                    move |app, result| {
                        let mut result = Some(result);
                        answer(app, &mut |panel| match result.take() {
                            Some(Ok(page)) => panel.loaded(page, reset),
                            Some(Err(error)) => panel.error = Some(error.to_string()),
                            None => {}
                        });
                    },
                );
            }
            Action::Inspect(revision) => {
                panel.pending = true;
                panel.error = None;
                panel.select(revision);
                self.request(
                    move |session, _| {
                        let comparison = session.compare_revisions(revision, checkpoint)?;
                        let preview = active.map(|(id, path)| {
                            session
                                .historical_preview(revision, &id)
                                .map_err(|error| format!("{path}: {error}"))
                        });
                        Ok((comparison, preview))
                    },
                    move |app, result| {
                        let mut result = Some(result);
                        answer(app, &mut |panel| match result.take() {
                            Some(Ok((comparison, preview))) => {
                                panel.inspected(comparison);
                                match preview {
                                    Some(Ok(preview)) => panel.previewed(preview),
                                    Some(Err(error)) => panel.error = Some(error),
                                    None => {}
                                }
                            }
                            Some(Err(error)) => panel.error = Some(error.to_string()),
                            None => {}
                        });
                    },
                );
            }
            Action::Name(label) => {
                panel.pending = true;
                panel.error = None;
                self.request(
                    move |session, link| {
                        link.settled()?;
                        session.name_checkpoint(&label)?;
                        session.state()
                    },
                    move |app, result| {
                        let mut error = None;
                        match result {
                            Ok(state) => {
                                app.notice = format!("Named history version {}.", state.checkpoint);
                                app.accept_state(state);
                            }
                            Err(cause) => error = Some(cause.to_string()),
                        }
                        answer(app, &mut |panel| match error.take() {
                            Some(error) => panel.error = Some(error),
                            None => panel.named(),
                        });
                    },
                );
            }
        }
    }

    fn request_close(&mut self) {
        if self.closing {
            return;
        }
        self.closing = true;
        let open = self
            .project
            .as_ref()
            .map(|project| (project.token.clone(), Arc::clone(&project.link)));
        let (workspace, reply) = (Arc::clone(&self.workspace), self.jobs.reply.clone());
        self.jobs.run(move || {
            let result = open.map_or(Ok(()), |(token, link)| {
                link.settled()?;
                workspace.close(&token, WINDOW)
            });
            reply.send(move |app| match result {
                Ok(()) => {
                    app.closed = true;
                    app.ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                Err(error) => {
                    app.closing = false;
                    app.fail(format!("The window remains open. {error}"));
                }
            });
        });
    }

    fn active_file(&self) -> Option<&SnapshotFile> {
        let id = &self.document.as_ref()?.view.file_id;
        let files = &self.project.as_ref()?.info.files;
        files.iter().find(|file| file.id == *id)
    }

    // --- Layout ---

    fn toolbar(&mut self, ui: &mut Ui, palette: &Palette) {
        ui.horizontal_wrapped(|ui| {
            ui.heading("OpenLaTeX");
            if let Some(project) = &self.project {
                ui.label(RichText::new(&project.name).color(palette.secondary))
                    .on_hover_text(project.root.display().to_string());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if self.busy {
                    "Opening…"
                } else {
                    "Open folder…"
                };
                if ui
                    .add_enabled(!self.busy, egui::Button::new(label))
                    .clicked()
                {
                    self.open_folder();
                }
                if ui.button("About & licenses").clicked() {
                    self.about = true;
                }
                if self.project.is_none() {
                    return;
                }
                let ready = !self.busy && !self.failed;
                if ui
                    .add_enabled(ready, egui::Button::new("Export source…"))
                    .clicked()
                {
                    self.export_source(0);
                }
                let open = self.history.is_some();
                if ui.selectable_label(open, "History").clicked() {
                    self.history = (!open).then(HistoryPanel::default);
                }
                if ui.add_enabled(ready, egui::Button::new("Save")).clicked() {
                    self.save_then(|_| {});
                }
            });
        });
    }

    fn error_bar(&mut self, ui: &mut Ui, palette: &Palette) {
        let Some(error) = self.error.clone() else {
            return;
        };
        egui::Frame::new()
            .fill(palette.error_surface)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.colored_label(
                    palette.error,
                    RichText::new("Operation not completed").strong(),
                );
                ui.label(error);
                ui.horizontal_wrapped(|ui| {
                    if !self.failed {
                        if ui.button("Dismiss").clicked() {
                            self.error = None;
                        }
                        return;
                    }
                    if ui.button("Copy unsaved source").clicked()
                        && let Some(document) = &self.document
                    {
                        ui.copy_text(document.editor.text().to_owned());
                        self.notice =
                            "The unsaved source was copied. Keep it before reloading.".into();
                    }
                    if !self.confirm_reload {
                        self.confirm_reload = ui.button("Reload accepted version…").clicked();
                        return;
                    }
                    ui.label("This replaces the displayed text. Copy it first.");
                    if ui.button("Replace displayed text").clicked() {
                        self.reload_accepted();
                    }
                    if ui.button("Keep displayed text").clicked() {
                        self.confirm_reload = false;
                    }
                });
            });
    }

    fn setup_form(&mut self, ui: &mut Ui, palette: &Palette) {
        let Some(setup) = &mut self.setup else {
            return;
        };
        let (mut submit, mut cancel) = (false, false);
        let existing = setup.project.has_history;
        ui.set_max_width(560.0);
        ui.add_space(24.0);
        ui.heading(if existing {
            "Open portable project"
        } else {
            "Enable local editing history"
        });
        ui.monospace(setup.project.summary.root.display().to_string());
        ui.label(if existing {
            "The project’s recorded source, settings, and history will open together."
        } else {
            "Source files stay in this folder. A hidden .openlatex folder will store local recovery history, including earlier and deleted content. It is not a separate-device backup."
        });
        if !existing {
            let shown = if setup.root_file.is_empty() {
                "Choose the document root"
            } else {
                &setup.root_file
            };
            egui::ComboBox::from_label("Main TeX file")
                .selected_text(shown.to_owned())
                .show_ui(ui, |ui| {
                    for path in &setup.project.root_candidates {
                        ui.selectable_value(&mut setup.root_file, path.clone(), path);
                    }
                });
            let shown = ENGINES.iter().find(|(id, _)| *id == setup.engine);
            egui::ComboBox::from_label("Engine")
                .selected_text(shown.map_or("", |(_, name)| *name))
                .show_ui(ui, |ui| {
                    for (id, name) in ENGINES {
                        ui.selectable_value(&mut setup.engine, id, name);
                    }
                });
            ui.label(
                RichText::new(
                    "The engine is recorded with the project. This version does not compile.",
                )
                .color(palette.secondary),
            );
        }
        let label = ui.label("Local author name");
        let author = ui
            .text_edit_singleline(&mut self.preferences.author)
            .labelled_by(label.id);
        submit |= author.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        ui.label(
            RichText::new("This name is stored with local revisions, not an account. No sign-in or network service is used.")
                .color(palette.secondary),
        );
        let ready = !self.busy
            && !self.preferences.author.trim().is_empty()
            && (existing || !setup.root_file.is_empty());
        ui.horizontal(|ui| {
            let text = if existing {
                "Open project"
            } else {
                "Enable history and edit"
            };
            submit |= ui.add_enabled(ready, primary(palette, text)).clicked();
            cancel = ui.button("Cancel").clicked();
        });
        if submit && ready {
            self.activate();
        } else if cancel && let Some(setup) = self.setup.take() {
            let (workspace, reply) = (Arc::clone(&self.workspace), self.jobs.reply.clone());
            self.jobs.run(move || {
                if let Err(error) = workspace.close(&setup.project.token, WINDOW) {
                    reply.send(move |app| app.fail(error));
                }
            });
        }
    }

    fn home(&mut self, ui: &mut Ui, palette: &Palette) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.28);
            ui.heading("Your source, in your folder.");
            ui.label("Open an ordinary LaTeX project to edit its source and document view with portable local history.");
            ui.add_space(8.0);
            if ui
                .add_enabled(!self.busy, primary(palette, "Open project folder…"))
                .clicked()
            {
                self.open_folder();
            }
            ui.add_space(8.0);
            ui.label(
                RichText::new("Alpha version. It edits source and shows PDFs that are already in the folder. It does not compile LaTeX yet.")
                    .color(palette.secondary),
            );
        });
    }

    fn controls(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.toggle_value(&mut self.navigator, "Files");
            ui.toggle_value(&mut self.outline, "Outline");
            ui.separator();
            let undo = self.save.can_undo && !self.failed;
            if ui.add_enabled(undo, egui::Button::new("Undo")).clicked() {
                self.undo(false);
            }
            let redo = self.save.can_redo && !self.failed;
            if ui.add_enabled(redo, egui::Button::new("Redo")).clicked() {
                self.undo(true);
            }
            ui.separator();
            let views = [
                (Focus::Both, "Editor and PDF"),
                (Focus::Editor, "Editor only"),
                (Focus::Pdf, "PDF only"),
            ];
            let shown = views.iter().find(|(focus, _)| *focus == self.focus);
            egui::ComboBox::from_label("View")
                .selected_text(shown.map_or("", |(_, name)| *name))
                .show_ui(ui, |ui| {
                    for (focus, name) in views {
                        ui.selectable_value(&mut self.focus, focus, name);
                    }
                });
        });
    }

    fn navigator(&mut self, ui: &mut Ui) {
        let label = ui.label("Find a file");
        ui.add(
            egui::TextEdit::singleline(&mut self.file_filter)
                .hint_text("File name or path")
                .desired_width(f32::INFINITY),
        )
        .labelled_by(label.id);
        let active = self.active_file().map(|file| file.id.clone());
        let filter = self.file_filter.to_lowercase();
        let mut chosen = None;
        let mut heading = None;
        egui::ScrollArea::vertical()
            .id_salt("navigator")
            .auto_shrink(false)
            .show(ui, |ui| {
                let files = self.project.iter().flat_map(|project| &project.info.files);
                for file in files.filter(|file| file.path.to_lowercase().contains(&filter)) {
                    let selected = active.as_ref() == Some(&file.id);
                    let row = egui::Button::selectable(selected, file.path.as_str())
                        .min_size(egui::vec2(ui.available_width(), 0.0))
                        .truncate();
                    if ui.add(row).on_hover_text(&file.path).clicked() {
                        chosen = Some(file.clone());
                    }
                }
                let Some(document) = self.document.as_ref().filter(|_| self.outline) else {
                    return;
                };
                ui.separator();
                ui.strong("Outline");
                let mut empty = true;
                for node in &document.view.projection.nodes {
                    if node.kind != NodeKind::Heading {
                        continue;
                    }
                    empty = false;
                    let text = node
                        .text
                        .as_deref()
                        .or(document.view.source.get(node.content.clone()))
                        .unwrap_or("");
                    let row = egui::Button::selectable(false, text)
                        .min_size(egui::vec2(ui.available_width(), 0.0))
                        .truncate();
                    if ui.add(row).clicked() {
                        heading = Some(node.source.clone());
                    }
                }
                if empty {
                    ui.weak("No headings in this file.");
                }
            });
        if let Some(file) = chosen {
            self.select_file(file);
        }
        if let (Some(range), Some(document)) = (heading, &mut self.document) {
            if self.visual {
                document.visual.place(range.start);
            }
            document.editor.select(range);
        }
    }

    fn editor_pane(&mut self, ui: &mut Ui, palette: &Palette) {
        let mut chosen = None;
        let mut go = false;
        let active = self
            .document
            .as_ref()
            .map(|open| open.view.file_id.as_str());
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for id in &self.tabs {
                        let files = self.project.iter().flat_map(|project| &project.info.files);
                        if let Some(file) = files.into_iter().find(|file| file.id == *id)
                            && ui
                                .selectable_label(active == Some(id), &file.path)
                                .clicked()
                        {
                            chosen = Some(file.clone());
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.visual, false, "Source");
                    ui.selectable_value(&mut self.visual, true, "Visual");
                    if self.visual {
                        return;
                    }
                    ui.separator();
                    let label = ui.label("Line");
                    let field = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.line)
                                .hint_text("1")
                                .desired_width(52.0),
                        )
                        .labelled_by(label.id);
                    go = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    go |= ui.button("Go").clicked();
                });
            });
        if let Some(file) = chosen {
            self.select_file(file);
        }
        let Some(document) = &mut self.document else {
            ui.weak("Choose a source file to edit.");
            return;
        };
        if go {
            document
                .editor
                .go_to_line(self.line.trim().parse().unwrap_or(1));
        }
        document.editor.read_only = self.failed || self.replacing > 0;
        // The Visual editor works on LaTeX; other text files open in Source.
        let files = self.project.iter().flat_map(|project| &project.info.files);
        let latex = files
            .into_iter()
            .find(|file| file.id == document.view.file_id)
            .is_some_and(|file| extension(&file.path) == "tex");
        if self.visual && latex {
            for action in document.visual.show(ui, &mut document.editor, palette) {
                match action {
                    visual_editor::Action::Editor(action) => {
                        self.editor_action(action, EditOrigin::Visual);
                    }
                    visual_editor::Action::Source(range) => {
                        self.visual = false;
                        if let Some(document) = &mut self.document {
                            document.editor.select(range);
                        }
                    }
                    visual_editor::Action::Include(path) => self.open_include(&path),
                }
            }
            return;
        }
        if self.visual {
            ui.weak("Visual editing is for .tex files. This file is shown as source.");
        }
        for action in document.editor.show(ui, palette) {
            self.editor_action(action, EditOrigin::Source);
        }
    }

    fn editor_action(&mut self, action: source_editor::Action, origin: EditOrigin) {
        match action {
            source_editor::Action::Change { change, group } => {
                self.change_source(change, group, origin);
            }
            source_editor::Action::Undo => self.undo(false),
            source_editor::Action::Redo => self.undo(true),
            source_editor::Action::Save => self.save_then(|_| {}),
        }
    }

    fn open_include(&mut self, path: &str) {
        let with_extension = format!("{path}.tex");
        let files = self.project.iter().flat_map(|project| &project.info.files);
        let file = files
            .into_iter()
            .find(|file| file.path == path || file.path == with_extension)
            .cloned();
        match file {
            Some(file) => self.select_file(file),
            None => self.fail(format!("The project has no file named {path}.")),
        }
    }

    fn pdf_pane(&mut self, ui: &mut Ui, palette: &Palette) {
        let shown = self.pdf.as_ref().map(|pdf| pdf.file.clone());
        let files = self.project.iter().flat_map(|project| &project.info.files);
        let pdfs: Vec<&SnapshotFile> = files
            .into_iter()
            .filter(|file| extension(&file.path) == "pdf")
            .collect();
        let mut chosen = None;
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let current = pdfs.iter().find(|file| Some(&file.id) == shown.as_ref());
                    let label = ui.label("Project PDF");
                    egui::ComboBox::from_id_salt("project-pdf")
                        .selected_text(
                            current.map_or("Choose an existing PDF", |file| file.path.as_str()),
                        )
                        .show_ui(ui, |ui| {
                            for file in &pdfs {
                                let selected = Some(&file.id) == shown.as_ref();
                                if ui.selectable_label(selected, &file.path).clicked() {
                                    chosen = Some((*file).clone());
                                }
                            }
                        })
                        .response
                        .labelled_by(label.id);
                    if shown.is_some() {
                        ui.label(RichText::new("Build revision unknown").color(palette.secondary));
                    }
                });
            });
        if let Some(file) = chosen {
            self.open_pdf(file);
        }
        if let Some(pdf) = &mut self.pdf {
            if pdf.show(ui, palette) {
                self.save_pdf_copy();
            }
            return;
        }
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.3);
            ui.label("No PDF is open.");
            ui.label(
                RichText::new("This version does not compile LaTeX. Choose a PDF that is already in the project folder.")
                    .color(palette.secondary),
            );
        });
    }

    fn body(&mut self, ui: &mut Ui, palette: &Palette) {
        let area = ui.available_rect_before_wrap();
        match self.focus {
            Focus::Editor => return self.editor_pane(ui, palette),
            Focus::Pdf => return self.pdf_pane(ui, palette),
            Focus::Both => {}
        }
        let edge = area.left() + area.width() * self.preferences.split / 100.0;
        let bar = egui::Rect::from_x_y_ranges(edge - 4.0..=edge + 4.0, area.y_range());
        self.split_bar(ui, bar, area, palette);
        let left = egui::Rect::from_min_max(area.min, egui::pos2(bar.left(), area.bottom()));
        ui.scope_builder(
            egui::UiBuilder::new().id_salt("editor-pane").max_rect(left),
            |ui| {
                ui.set_clip_rect(left.intersect(ui.clip_rect()));
                self.editor_pane(ui, palette);
            },
        );
        let right = egui::Rect::from_min_max(egui::pos2(bar.right(), area.top()), area.max);
        ui.scope_builder(
            egui::UiBuilder::new().id_salt("pdf-pane").max_rect(right),
            |ui| {
                ui.set_clip_rect(right.intersect(ui.clip_rect()));
                self.pdf_pane(ui, palette);
            },
        );
        ui.advance_cursor_after_rect(area);
    }

    fn split_bar(&mut self, ui: &Ui, bar: egui::Rect, area: egui::Rect, palette: &Palette) {
        let id = Id::unique("pane-width");
        let response = ui
            .interact(bar, id, egui::Sense::click_and_drag())
            .on_hover_and_drag_cursor(egui::CursorIcon::ResizeHorizontal);
        let before = self.preferences.split;
        let mut split = before;
        if let Some(position) = response
            .interact_pointer_pos()
            .filter(|_| response.dragged())
        {
            split = (position.x - area.left()) / area.width() * 100.0;
        }
        if response.clicked() {
            response.request_focus();
        }
        if response.has_focus() {
            let filter = egui::EventFilter {
                horizontal_arrows: true,
                ..Default::default()
            };
            ui.memory_mut(|memory| memory.set_focus_lock_filter(id, filter));
            ui.input(|i| {
                split += 2.0 * i.num_presses(Key::ArrowRight) as f32;
                split -= 2.0 * i.num_presses(Key::ArrowLeft) as f32;
                if i.key_pressed(Key::Home) {
                    split = 25.0;
                }
                if i.key_pressed(Key::End) {
                    split = 75.0;
                }
            });
        }
        self.preferences.split = split.clamp(25.0, 75.0);
        let value = f64::from(self.preferences.split.round());
        ui.ctx().accesskit_node_builder(id, |node| {
            node.set_role(egui::accesskit::Role::Splitter);
            node.set_label("Editor pane width");
            node.set_numeric_value(value);
            node.set_min_numeric_value(25.0);
            node.set_max_numeric_value(75.0);
        });
        let moved = before != self.preferences.split;
        if (response.drag_stopped() || (moved && !response.dragged()))
            && let Err(error) = self.preferences.store()
        {
            self.fail(format!("The pane width could not be remembered: {error}"));
        }
        let color = if response.has_focus() || response.hovered() || response.dragged() {
            palette.accent
        } else {
            palette.border
        };
        ui.painter()
            .vline(bar.center().x, bar.y_range(), egui::Stroke::new(1.0, color));
    }

    fn status(&self) -> &'static str {
        if self.failed {
            "Displayed edits need recovery"
        } else if self.save.error.is_some() {
            "Save failed"
        } else if self.pending > 0 {
            "Accepting edits…"
        } else if self.save.is_saved() {
            "Saved locally"
        } else {
            "Saving…"
        }
    }

    fn about_window(&mut self, palette: &Palette) {
        if !self.about {
            return;
        }
        let modal = egui::Modal::new(Id::unique("about")).show(&self.ctx, |ui| {
            ui.set_width(640.0);
            let close = ui
                .horizontal(|ui| {
                    ui.heading("About OpenLaTeX & licenses");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.button("Close").clicked()
                    })
                    .inner
                })
                .inner;
            egui::ScrollArea::vertical().max_height(460.0).show(ui, |ui| {
                ui.label("OpenLaTeX is free software. Original application code is licensed under the MIT License.");
                ui.label("Copyright © 2026 Anshuman Tripathy.");
                ui.label("You may use, modify, and redistribute it. Copies must keep the copyright notice and the license text.");
                ui.label(RichText::new("No warranty.").strong());
                ui.label("This software is provided without warranty, including the implied warranties of merchantability or fitness for a particular purpose, to the extent permitted by law. The full license below governs.");
                ui.label("Third-party components retain their own licenses and notices. The complete documents below are part of the application; viewing them does not contact an external service.");
                for (title, text) in [
                    ("Application license: LICENSE", LICENSE),
                    ("Third-party licenses: THIRD_PARTY_NOTICES.txt", NOTICES),
                ] {
                    ui.collapsing(title, |ui| {
                        // Only visible lines are laid out; the notices have thousands.
                        let lines: Vec<&str> = text.lines().collect();
                        let font = egui::FontId::monospace(11.0);
                        let height = ui.fonts_mut(|fonts| fonts.row_height(&font));
                        egui::ScrollArea::both()
                            .id_salt(title)
                            .auto_shrink([false, true])
                            .max_height(320.0)
                            .show_rows(ui, height, lines.len(), |ui, rows| {
                                for line in &lines[rows] {
                                    let line = RichText::new(*line).font(font.clone());
                                    ui.add(egui::Label::new(line.color(palette.text)).extend());
                                }
                            });
                    });
                }
            });
            close
        });
        if modal.inner || modal.should_close() {
            self.about = false;
        }
    }
}

fn primary<'a>(palette: &Palette, text: &'a str) -> egui::Button<'a> {
    egui::Button::new(RichText::new(text).color(palette.on_accent)).fill(palette.accent)
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        for done in self.jobs.finished() {
            done(self);
        }
        self.poll();
        if ctx.input(|i| i.viewport().close_requested()) && !self.closed {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.request_close();
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let palette = Palette::of(ui.ctx().theme());
        let chrome = egui::Frame::new()
            .fill(palette.chrome)
            .inner_margin(egui::Margin::symmetric(12, 7));
        egui::Panel::top("toolbar")
            .frame(chrome)
            .show(ui, |ui| self.toolbar(ui, palette));
        egui::Panel::bottom("status").frame(chrome).show(ui, |ui| {
            ui.horizontal(|ui| {
                if self.project.is_some() {
                    ui.label(self.status());
                    ui.separator();
                }
                ui.add(egui::Label::new(&self.notice).truncate());
            });
        });
        if self.error.is_some() {
            egui::Panel::top("error")
                .frame(egui::Frame::new())
                .show(ui, |ui| self.error_bar(ui, palette));
        }
        if self.setup.is_some() || self.project.is_none() {
            egui::CentralPanel::default().show(ui, |ui| {
                if self.setup.is_some() {
                    self.setup_form(ui, palette);
                } else {
                    self.home(ui, palette);
                }
            });
        } else {
            egui::Panel::top("controls")
                .frame(chrome)
                .show(ui, |ui| self.controls(ui));
            if self.navigator {
                egui::Panel::left("navigator")
                    .default_size(210.0)
                    .size_range(150.0..=360.0)
                    .show(ui, |ui| self.navigator(ui));
            }
            if self.history.is_some() {
                let active = self.active_file().cloned();
                let checkpoint = self.save.checkpoint;
                let actions = egui::Panel::right("history")
                    .default_size(300.0)
                    .size_range(240.0..=480.0)
                    .show(ui, |ui| {
                        self.history.as_mut().map_or_else(Vec::new, |panel| {
                            panel.show(ui, palette, checkpoint, active.as_ref())
                        })
                    })
                    .inner;
                for action in actions {
                    self.history_action(action);
                }
            }
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(palette.surface))
                .show(ui, |ui| self.body(ui, palette));
        }
        self.about_window(palette);
    }

    /// Reached without a close request when the system ends the application, so finish the work here.
    fn on_exit(&mut self) {
        self.jobs.finish();
        if let Some(project) = self.project.as_ref().filter(|_| !self.closed)
            && let Err(error) = self.workspace.close(&project.token, WINDOW)
        {
            eprintln!("OpenLaTeX could not save the project while quitting: {error}");
        }
    }
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod app_tests;
