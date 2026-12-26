mod query;
use query::Query;
pub use query::{DocumentView, HistoricalPreview, SessionInfo};

mod undo;

use openlatex_document::Projection;
use undo::{Action, Journal};
pub use undo::{EditOrigin, FormatEdit, FormatRange, NodeBatch, NodeEdit, NodeReplacement};

use crate::{CheckpointFile, FlushReason, History, ProjectSettings, Revision, SnapshotFile};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    io,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const COMMAND_CAPACITY: usize = 64;
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(1);

type Reply<T> = SyncSender<io::Result<T>>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveState {
    pub visible_revision: u64,
    pub accepted_revision: u64,
    pub durable_revision: u64,
    pub checkpoint: i64,
    pub saving: bool,
    pub error: Option<String>,
    pub can_undo: bool,
    pub can_redo: bool,
}

impl SaveState {
    pub fn is_saved(&self) -> bool {
        self.visible_revision == self.accepted_revision
            && self.accepted_revision == self.durable_revision
            && !self.saving
            && self.error.is_none()
    }
}

struct Shared {
    save: SaveState,
    files: Vec<SnapshotFile>,
    next_generation: u64,
    pending_edits: usize,
    rejected_visible: Option<u64>,
    persistence_failed: bool,
    stopped: bool,
}

enum Command {
    Read(String, Reply<String>),
    Select(String, Reply<String>),
    Projection(String, Reply<Projection>),
    Query(Query),
    Edit {
        expected: u64,
        generation: u64,
        action: Action,
        reply: Reply<u64>,
    },
    Flush(FlushReason, Reply<i64>),
    Reconcile(u64, Reply<()>),
    Copy(PathBuf, Reply<String>),
    Shutdown,
}

#[derive(Clone)]
pub struct EditingSession {
    inner: Arc<SessionInner>,
}

struct SessionInner {
    sender: SyncSender<Command>,
    shared: Arc<Mutex<Shared>>,
    worker: Option<JoinHandle<()>>,
}

impl EditingSession {
    pub fn create(root: &Path, settings: &ProjectSettings, actor: &str) -> io::Result<Self> {
        if actor.is_empty() {
            return Err(input_error("An editing session requires a named actor."));
        }
        let mut history = History::create(root)?;
        history.capture(settings, actor, None)?;
        start_session(history, actor.to_owned(), CHECKPOINT_INTERVAL)
    }

    pub fn open(root: &Path, actor: &str) -> io::Result<Self> {
        start_session(History::open(root)?, actor.to_owned(), CHECKPOINT_INTERVAL)
    }
}

pub(super) fn start_session(
    history: History,
    actor: String,
    auto_interval: Duration,
) -> io::Result<EditingSession> {
    if actor.is_empty() {
        return Err(input_error("An editing session requires a named actor."));
    }
    let shared = Arc::new(Mutex::new(Shared {
        save: SaveState {
            visible_revision: 0,
            accepted_revision: 0,
            durable_revision: 0,
            checkpoint: 0,
            saving: false,
            error: None,
            can_undo: false,
            can_redo: false,
        },
        files: Vec::new(),
        next_generation: 0,
        pending_edits: 0,
        rejected_visible: None,
        persistence_failed: false,
        stopped: false,
    }));
    let (sender, receiver) = mpsc::sync_channel(COMMAND_CAPACITY);
    let (ready, initialized) = mpsc::sync_channel(1);
    let worker_shared = Arc::clone(&shared);
    let worker = thread::Builder::new()
        .name("openlatex-editing".into())
        .spawn(move || {
            let _termination = WorkerTermination(Arc::clone(&worker_shared));
            match Worker::initialize(history, actor, auto_interval, worker_shared) {
                Ok(mut worker) => {
                    if ready.send(Ok(())).is_ok() {
                        let _ = worker.run(receiver);
                    }
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            }
        })?;
    match initialized.recv() {
        Ok(Ok(())) => Ok(EditingSession {
            inner: Arc::new(SessionInner {
                sender,
                shared,
                worker: Some(worker),
            }),
        }),
        result => {
            let _ = worker.join();
            match result {
                Ok(Err(error)) => Err(error),
                _ => Err(worker_stopped()),
            }
        }
    }
}

impl EditingSession {
    pub fn files(&self) -> io::Result<Vec<SnapshotFile>> {
        let shared = lock(&self.inner.shared)?;
        ensure_running(&shared)?;
        Ok(shared.files.clone())
    }

    pub fn read_file(&self, id: &str) -> io::Result<String> {
        self.request(|reply| Command::Read(id.to_owned(), reply))
    }

    pub fn select_file(&self, id: &str) -> io::Result<String> {
        self.request(|reply| Command::Select(id.to_owned(), reply))
    }

    pub fn edit(
        &self,
        id: &str,
        expected_accepted: u64,
        utf16_range: Range<usize>,
        replacement: &str,
    ) -> io::Result<u64> {
        self.submit(
            expected_accepted,
            Action::Text {
                id: id.to_owned(),
                range: utf16_range,
                replacement: replacement.to_owned(),
                group: None,
                origin: EditOrigin::Source,
            },
        )
    }

    pub fn edit_grouped(
        &self,
        id: &str,
        expected: u64,
        range: Range<usize>,
        replacement: &str,
        group: &str,
        origin: EditOrigin,
    ) -> io::Result<u64> {
        self.submit(
            expected,
            Action::Text {
                id: id.to_owned(),
                range,
                replacement: replacement.to_owned(),
                group: Some(group.to_owned()),
                origin,
            },
        )
    }

    pub fn projection(&self, id: &str) -> io::Result<Projection> {
        self.request(|reply| Command::Projection(id.to_owned(), reply))
    }

    pub fn edit_node(&self, edit: NodeEdit) -> io::Result<u64> {
        self.submit(edit.expected_revision, Action::Node(edit))
    }

    pub fn edit_nodes(&self, edit: NodeBatch) -> io::Result<u64> {
        self.submit(edit.expected_revision, Action::Nodes(edit))
    }

    pub fn format_visual(&self, edit: FormatEdit) -> io::Result<u64> {
        self.submit(edit.expected_revision, Action::Format(edit))
    }

    pub fn undo(&self, expected: u64) -> io::Result<u64> {
        self.submit(expected, Action::Undo)
    }

    pub fn redo(&self, expected: u64) -> io::Result<u64> {
        self.submit(expected, Action::Redo)
    }

    fn submit(&self, expected_accepted: u64, action: Action) -> io::Result<u64> {
        let (reply, result) = mpsc::sync_channel(1);
        {
            let mut shared = lock(&self.inner.shared)?;
            ensure_running(&shared)?;
            if shared.rejected_visible.is_some() {
                return Err(input_error(
                    "Reset the displayed text to the accepted buffer and reconcile before editing again.",
                ));
            }
            let generation = shared
                .next_generation
                .checked_add(1)
                .ok_or_else(|| io::Error::other("Editing generation exhausted."))?;
            shared.next_generation = generation;
            shared.save.visible_revision = generation;
            shared.pending_edits += 1;
            let command = Command::Edit {
                expected: expected_accepted,
                generation,
                action,
                reply,
            };
            if let Err(error) = self.inner.sender.try_send(command) {
                shared.pending_edits -= 1;
                shared.rejected_visible = Some(
                    shared
                        .rejected_visible
                        .map_or(generation, |previous| previous.min(generation)),
                );
                let error = queue_error(error);
                shared.save.error = Some(error.to_string());
                return Err(error);
            }
        }
        self.receive(result)
    }

    pub fn state(&self) -> io::Result<SaveState> {
        Ok(lock(&self.inner.shared)?.save.clone())
    }

    pub fn flush(&self, reason: FlushReason) -> io::Result<i64> {
        self.request(|reply| Command::Flush(reason, reply))
    }

    pub fn copy_to(&self, destination: &Path) -> io::Result<String> {
        let destination = destination.to_owned();
        self.request(|reply| Command::Copy(destination, reply))
    }

    pub fn reconcile_visible(&self, expected_accepted: u64) -> io::Result<()> {
        self.request(|reply| Command::Reconcile(expected_accepted, reply))
    }

    fn request<T>(&self, command: impl FnOnce(Reply<T>) -> Command) -> io::Result<T> {
        let (reply, result) = mpsc::sync_channel(1);
        let command = command(reply);
        {
            let mut shared = lock(&self.inner.shared)?;
            ensure_running(&shared)?;
            if let Err(error) = self.inner.sender.try_send(command) {
                let error = queue_error(error);
                shared.save.error = Some(error.to_string());
                return Err(error);
            }
        }
        self.receive(result)
    }

    fn receive<T>(&self, result: Receiver<io::Result<T>>) -> io::Result<T> {
        match result.recv() {
            Ok(result) => result,
            Err(_) => {
                let error = worker_stopped();
                let mut shared = lock(&self.inner.shared)?;
                shared.stopped = true;
                shared.save.saving = false;
                shared.save.error = Some(error.to_string());
                Err(error)
            }
        }
    }
}

impl Drop for SessionInner {
    fn drop(&mut self) {
        let worker = self.worker.take();
        let _ = self.sender.send(Command::Shutdown);
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }
}

struct WorkerTermination(Arc<Mutex<Shared>>);

impl Drop for WorkerTermination {
    fn drop(&mut self) {
        if let Ok(mut shared) = self.0.lock() {
            shared.stopped = true;
            shared.save.saving = false;
            if shared.save.error.is_none() {
                shared.save.error = Some(worker_stopped().to_string());
            }
        }
    }
}

struct Buffer {
    bytes: Vec<u8>,
    dirty: bool,
}

struct Worker {
    history: History,
    revision: Revision,
    actor: String,
    buffers: BTreeMap<String, Buffer>,
    accepted: u64,
    active_file: Option<String>,
    deadline: Option<Instant>,
    auto_interval: Duration,
    shared: Arc<Mutex<Shared>>,
    journal: Journal,
}

impl Worker {
    fn initialize(
        mut history: History,
        actor: String,
        auto_interval: Duration,
        shared: Arc<Mutex<Shared>>,
    ) -> io::Result<Self> {
        history.recover_pending()?;
        let latest = history
            .latest_revision()?
            .ok_or_else(|| input_error("Cannot open an editing session with empty history."))?;
        let revision = match history.verify_working_revision(&latest) {
            Ok(()) => latest,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let number = history.capture(&latest.settings, "External change", None)?;
                history.revision(number)?
            }
            Err(error) => return Err(error),
        };
        let number = revision.number;
        let files = revision.files.clone();
        {
            let mut state = lock(&shared)?;
            state.files = files;
            state.save.checkpoint = number;
        }
        Ok(Self {
            history,
            revision,
            actor,
            buffers: BTreeMap::new(),
            accepted: 0,
            active_file: None,
            deadline: None,
            auto_interval,
            shared,
            journal: Journal::default(),
        })
    }

    fn run(&mut self, receiver: Receiver<Command>) -> io::Result<()> {
        loop {
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                let _ = self.checkpoint(FlushReason::Automatic, false);
                continue;
            }
            let command = if let Some(deadline) = self.deadline {
                match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(command) => command,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => {
                        self.shutdown();
                        return Ok(());
                    }
                }
            } else {
                match receiver.recv() {
                    Ok(command) => command,
                    Err(_) => {
                        self.shutdown();
                        return Ok(());
                    }
                }
            };
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                let _ = self.checkpoint(FlushReason::Automatic, false);
            }
            match command {
                Command::Read(id, reply) => {
                    let _ = reply.send(self.read(&id));
                }
                Command::Select(id, reply) => {
                    let _ = reply.send(self.select(&id));
                }
                Command::Query(query) => self.query(query),
                Command::Projection(id, reply) => {
                    let _ = reply.send(self.projection(&id));
                }
                Command::Edit {
                    expected,
                    generation,
                    action,
                    reply,
                } => {
                    let result = self.apply_action(expected, generation, action);
                    {
                        let mut shared = lock(&self.shared)?;
                        shared.pending_edits -= 1;
                        (shared.save.can_undo, shared.save.can_redo) = self.journal.availability();
                        match &result {
                            Ok(_) => shared.save.accepted_revision = generation,
                            Err(error) => {
                                shared.rejected_visible = Some(
                                    shared
                                        .rejected_visible
                                        .map_or(generation, |previous| previous.min(generation)),
                                );
                                shared.save.error = Some(error.to_string());
                            }
                        }
                    }
                    let _ = reply.send(result);
                }
                Command::Flush(reason, reply) => {
                    let _ = reply.send(self.checkpoint(reason, true));
                }
                Command::Reconcile(expected, reply) => {
                    let _ = reply.send(self.reconcile(expected));
                }
                Command::Copy(destination, reply) => {
                    let _ = reply.send(self.copy(&destination));
                }
                Command::Shutdown => {
                    self.shutdown();
                    return Ok(());
                }
            }
        }
    }

    fn load(&mut self, id: &str) -> io::Result<&mut Buffer> {
        if !self.buffers.contains_key(id) {
            let file = self
                .revision
                .files
                .iter()
                .find(|file| file.id == id)
                .ok_or_else(|| input_error("Unknown project file identity."))?;
            use std::io::Read;
            let object = self.history.open_verified_object(&file.object)?;
            let length = object.metadata()?.len();
            if length > 16 * 1024 * 1024 {
                return Err(input_error(
                    "This source file exceeds the 16 MiB editing limit. Its bytes remain available in project history and source exports.",
                ));
            }
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(length as usize)
                .map_err(io::Error::other)?;
            object.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
            if bytes.len() > 16 * 1024 * 1024 {
                return Err(input_error(
                    "The source file grew beyond the editing limit while loading.",
                ));
            }
            std::str::from_utf8(&bytes).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "The selected file is not UTF-8 text.",
                )
            })?;
            self.buffers.insert(
                id.to_owned(),
                Buffer {
                    bytes,
                    dirty: false,
                },
            );
        }
        self.buffers
            .get_mut(id)
            .ok_or_else(|| io::Error::other("Accepted buffer is unavailable."))
    }

    fn read(&mut self, id: &str) -> io::Result<String> {
        let buffer = self.load(id)?;
        let text = std::str::from_utf8(&buffer.bytes).map_err(io::Error::other)?;
        Ok(text.to_owned())
    }

    fn select(&mut self, id: &str) -> io::Result<String> {
        let text = self.read(id)?;
        if self
            .active_file
            .as_deref()
            .is_some_and(|active| active != id)
        {
            self.checkpoint(FlushReason::FileSwitch, true)?;
        }
        self.active_file = Some(id.to_owned());
        Ok(text)
    }

    fn reconcile(&mut self, expected: u64) -> io::Result<()> {
        let mut shared = lock(&self.shared)?;
        if expected != self.accepted || shared.pending_edits != 0 {
            return Err(input_error(
                "The accepted revision changed before display reconciliation.",
            ));
        }
        shared.save.visible_revision = expected;
        shared.rejected_visible = None;
        if !shared.persistence_failed {
            shared.save.error = None;
        }
        Ok(())
    }

    fn checkpoint(&mut self, reason: FlushReason, require_reconciled: bool) -> io::Result<i64> {
        {
            let mut shared = lock(&self.shared)?;
            if require_reconciled
                && (shared.rejected_visible.is_some()
                    || shared.save.visible_revision != self.accepted)
            {
                let error =
                    input_error("Unaccepted displayed text must be reconciled before saving.");
                shared.save.error = Some(error.to_string());
                return Err(error);
            }
            shared.save.saving = true;
        }
        self.deadline = None;
        match self.write_checkpoint(reason) {
            Ok(revision) => {
                let number = revision.number;
                let files = revision.files.clone();
                for buffer in self.buffers.values_mut() {
                    buffer.dirty = false;
                }
                self.revision = revision;
                let mut shared = lock(&self.shared)?;
                shared.save.saving = false;
                shared.files = files;
                shared.save.durable_revision = self.accepted;
                shared.save.checkpoint = number;
                shared.persistence_failed = false;
                if shared.rejected_visible.is_none()
                    && shared.save.visible_revision == self.accepted
                {
                    shared.save.error = None;
                } else if require_reconciled {
                    let error = input_error("New displayed text has not yet been accepted.");
                    shared.save.error = Some(error.to_string());
                    return Err(error);
                }
                Ok(number)
            }
            Err(error) => {
                let mut shared = lock(&self.shared)?;
                shared.save.saving = false;
                shared.persistence_failed = true;
                shared.save.error = Some(error.to_string());
                Err(error)
            }
        }
    }

    fn copy(&mut self, destination: &Path) -> io::Result<String> {
        self.checkpoint(FlushReason::Save, true)?;
        self.history.copy_project(destination)
    }

    fn write_checkpoint(&mut self, reason: FlushReason) -> io::Result<Revision> {
        self.history.recover_pending()?;
        let base = self
            .history
            .latest_revision()?
            .ok_or_else(|| io::Error::other("The editing session history is empty."))?;
        let changes: Vec<_> = self
            .buffers
            .iter()
            .filter(|(_, buffer)| buffer.dirty)
            .map(|(id, buffer)| CheckpointFile {
                file_id: id,
                contents: &buffer.bytes,
            })
            .collect();
        let number = match self
            .history
            .checkpoint_files(base.number, &changes, &self.actor, reason)
        {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let loaded = base
                    .files
                    .iter()
                    .filter(|file| self.buffers.contains_key(&file.id));
                let Some(base) = record_external_change(&mut self.history, &base, loaded)? else {
                    return Err(error);
                };
                self.history
                    .checkpoint_files(base, &changes, &self.actor, reason)?
            }
            result => result?,
        };
        self.history.revision(number)
    }

    fn shutdown(&mut self) {
        if self.buffers.values().any(|buffer| buffer.dirty) {
            let _ = self.checkpoint(FlushReason::Close, false);
        }
    }
}

/// Records outside changes as their own version, as opening a project does, so that a new PDF or log file does
/// not block saving. Returns `None` when a file loaded in this session changed: that is a real conflict.
fn record_external_change<'a>(
    history: &mut History,
    base: &Revision,
    loaded: impl Iterator<Item = &'a SnapshotFile> + Clone,
) -> io::Result<Option<i64>> {
    history.recover_pending()?;
    for file in loaded.clone() {
        if !history.matches_working_file(file)? {
            return Ok(None);
        }
    }
    let number = history.capture(&base.settings, "External change", None)?;
    let captured = history.revision(number)?;
    // A loaded file can still change between the check above and the capture.
    let unchanged = loaded.clone().all(|file| {
        captured
            .files
            .iter()
            .any(|next| next.id == file.id && next.object == file.object)
    });
    Ok(unchanged.then_some(number))
}

fn lock(shared: &Mutex<Shared>) -> io::Result<MutexGuard<'_, Shared>> {
    shared
        .lock()
        .map_err(|_| io::Error::other("The editing session state lock is poisoned."))
}

fn ensure_running(shared: &Shared) -> io::Result<()> {
    if shared.stopped {
        Err(worker_stopped())
    } else {
        Ok(())
    }
}

fn queue_error<T>(error: TrySendError<T>) -> io::Error {
    match error {
        TrySendError::Full(_) => io::Error::new(
            io::ErrorKind::WouldBlock,
            "The editing session command queue is full; pending text has not been saved.",
        ),
        TrySendError::Disconnected(_) => worker_stopped(),
    }
}

fn worker_stopped() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "The editing session worker stopped.",
    )
}

fn input_error(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn a_rejected_save_barrier_does_not_cancel_accepted_work_due_for_autosave() {
        let root = tempdir().unwrap();
        std::fs::write(root.path().join("main.tex"), b"Original").unwrap();
        let mut history = History::create(root.path()).unwrap();
        let settings = ProjectSettings {
            root_file: "main.tex".into(),
            engine: "pdflatex".into(),
            runtime: "deadline-fixture".into(),
        };
        history.capture(&settings, "Ada", None).unwrap();
        let shared = Arc::new(Mutex::new(Shared {
            save: SaveState {
                visible_revision: 0,
                accepted_revision: 0,
                durable_revision: 0,
                checkpoint: 0,
                saving: false,
                error: None,
                can_undo: false,
                can_redo: false,
            },
            files: Vec::new(),
            next_generation: 0,
            pending_edits: 0,
            rejected_visible: None,
            persistence_failed: false,
            stopped: false,
        }));
        let mut worker = Worker::initialize(
            history,
            "Ada".into(),
            Duration::from_secs(3600),
            Arc::clone(&shared),
        )
        .unwrap();
        let id = worker.revision.files[0].id.clone();
        worker
            .apply_action(
                0,
                1,
                Action::Text {
                    id: id.clone(),
                    range: 0..8,
                    replacement: "Accepted".into(),
                    group: None,
                    origin: EditOrigin::Source,
                },
            )
            .unwrap();
        {
            let mut state = shared.lock().unwrap();
            state.save.visible_revision = 2;
            state.save.accepted_revision = 1;
            state.rejected_visible = Some(2);
        }
        assert!(worker.checkpoint(FlushReason::Save, true).is_err());
        assert_eq!(worker.read(&id).unwrap(), "Accepted");
        worker.deadline = worker.deadline.map(|_| Instant::now());
        let due = worker
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline);
        assert!(
            due,
            "a rejected visible edit cancelled the accepted work's automatic checkpoint"
        );
        worker.checkpoint(FlushReason::Automatic, false).unwrap();
        assert_eq!(
            std::fs::read(root.path().join("main.tex")).unwrap(),
            b"Accepted"
        );
        let state = shared.lock().unwrap();
        assert_eq!(state.save.durable_revision, 1);
        assert!(!state.save.is_saved());
    }
}
