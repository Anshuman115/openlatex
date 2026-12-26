use crate::{EditingSession, ProjectSettings};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

/// Shares one live editing session per canonical project folder.
#[derive(Default)]
pub struct SessionRegistry {
    sessions: Mutex<BTreeMap<PathBuf, Weak<EditingSession>>>,
}

impl SessionRegistry {
    pub fn open(&self, root: &Path, actor: &str) -> io::Result<Arc<EditingSession>> {
        self.acquire(root, actor, None)
    }

    pub fn open_or_create(
        &self,
        root: &Path,
        settings: &ProjectSettings,
        actor: &str,
    ) -> io::Result<Arc<EditingSession>> {
        self.acquire(root, actor, Some(settings))
    }

    fn acquire(
        &self,
        root: &Path,
        actor: &str,
        initial: Option<&ProjectSettings>,
    ) -> io::Result<Arc<EditingSession>> {
        let root = fs::canonicalize(root)?;
        if !fs::metadata(&root)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A project session requires an existing project folder.",
            ));
        }
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| io::Error::other("The project session registry lock is poisoned."))?;
        if let Some(session) = sessions.get(&root).and_then(Weak::upgrade) {
            return Ok(session);
        }
        sessions.retain(|_, session| session.strong_count() > 0);
        let session = Arc::new(
            match (fs::symlink_metadata(root.join(".openlatex")), initial) {
                (Err(error), Some(settings)) if error.kind() == io::ErrorKind::NotFound => {
                    EditingSession::create(&root, settings, actor)?
                }
                _ => EditingSession::open(&root, actor)?,
            },
        );
        sessions.insert(root, Arc::downgrade(&session));
        Ok(session)
    }
}
