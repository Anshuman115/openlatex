use openlatex_history::{
    EditingSession, FlushReason, ProjectSettings, SessionInfo, SessionRegistry,
};
use openlatex_project::{EntryKind, ProjectSummary};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectedProject {
    #[serde(flatten)]
    pub summary: ProjectSummary,
    pub token: String,
    pub has_history: bool,
    pub root_candidates: Vec<String>,
}

struct ProjectAccess {
    root: PathBuf,
    directory: File,
    window: String,
    files: BTreeSet<String>,
    session: Option<Arc<EditingSession>>,
}

#[derive(Default)]
pub struct Workspace {
    registry: SessionRegistry,
    projects: Mutex<BTreeMap<String, ProjectAccess>>,
}

fn denied(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

fn open_directory(root: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(root)
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Project authorization is not qualified on this platform.",
        ))
    }
}

fn validate_access(access: &ProjectAccess, window: &str) -> io::Result<()> {
    if access.window != window {
        return Err(denied("This project is not authorized for this window."));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let held = access.directory.metadata()?;
        let current = fs::symlink_metadata(&access.root)?;
        if !current.is_dir() || current.dev() != held.dev() || current.ino() != held.ino() {
            return Err(denied(
                "The selected project folder changed. Open it again before accessing files.",
            ));
        }
    }
    Ok(())
}

impl Workspace {
    pub fn register(&self, summary: ProjectSummary, window: &str) -> io::Result<SelectedProject> {
        let directory = open_directory(&summary.root)?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let mut token = String::with_capacity(32);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for byte in random {
            token.push(HEX[(byte >> 4) as usize] as char);
            token.push(HEX[(byte & 15) as usize] as char);
        }
        let files: BTreeSet<String> = summary
            .entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::File)
            .map(|entry| entry.path.to_string_lossy().into_owned())
            .collect();
        let root_candidates = files
            .iter()
            .filter(|path| path.ends_with(".tex"))
            .cloned()
            .collect();
        let has_history = fs::symlink_metadata(summary.root.join(".openlatex")).is_ok();
        let access = ProjectAccess {
            root: summary.root.clone(),
            directory,
            window: window.to_owned(),
            files,
            session: None,
        };
        validate_access(&access, window)?;
        self.projects
            .lock()
            .map_err(|_| io::Error::other("Project access lock is poisoned."))?
            .insert(token.clone(), access);
        Ok(SelectedProject {
            summary,
            token,
            has_history,
            root_candidates,
        })
    }

    pub fn activate(
        &self,
        token: &str,
        window: &str,
        settings: ProjectSettings,
        actor: &str,
    ) -> io::Result<SessionInfo> {
        if actor.trim().is_empty() || actor.len() > 128 || actor.chars().any(char::is_control) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Enter an author name of 1 to 128 bytes without control characters.",
            ));
        }
        let mut projects = self
            .projects
            .lock()
            .map_err(|_| io::Error::other("Project access lock is poisoned."))?;
        let access = projects
            .get_mut(token)
            .ok_or_else(|| denied("Open the project with the native folder picker first."))?;
        validate_access(access, window)?;
        if let Some(session) = &access.session {
            return session.info();
        }
        let has_history = match fs::symlink_metadata(access.root.join(".openlatex")) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        if !has_history
            && (!access.files.contains(&settings.root_file)
                || !settings.root_file.ends_with(".tex"))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Choose an existing TeX root file from this project.",
            ));
        }
        let session = self
            .registry
            .open_or_create(&access.root, &settings, actor)?;
        validate_access(access, window)?;
        let info = session.info()?;
        access.session = Some(session);
        Ok(info)
    }

    pub fn session(&self, token: &str, window: &str) -> io::Result<Arc<EditingSession>> {
        let projects = self
            .projects
            .lock()
            .map_err(|_| io::Error::other("Project access lock is poisoned."))?;
        let access = projects
            .get(token)
            .ok_or_else(|| denied("This project is no longer open."))?;
        validate_access(access, window)?;
        access.session.as_ref().cloned().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "Choose project settings before editing.",
            )
        })
    }

    pub fn close(&self, token: &str, window: &str) -> io::Result<()> {
        let mut projects = self
            .projects
            .lock()
            .map_err(|_| io::Error::other("Project access lock is poisoned."))?;
        let access = projects
            .get(token)
            .ok_or_else(|| denied("This project is no longer open."))?;
        validate_access(access, window)?;
        if let Some(session) = &access.session {
            session.flush(FlushReason::Close)?;
        }
        projects.remove(token);
        Ok(())
    }

    pub fn subscribers(&self, session: &Arc<EditingSession>) -> io::Result<Vec<(String, String)>> {
        let projects = self
            .projects
            .lock()
            .map_err(|_| io::Error::other("Project access lock is poisoned."))?;
        Ok(projects
            .iter()
            .filter(|(_, access)| {
                access
                    .session
                    .as_ref()
                    .is_some_and(|other| Arc::ptr_eq(other, session))
            })
            .map(|(token, access)| (access.window.clone(), token.clone()))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openlatex_project::inspect_project;
    use tempfile::tempdir;
    fn settings() -> ProjectSettings {
        ProjectSettings {
            root_file: "main.tex".into(),
            engine: "pdflatex".into(),
            runtime: "fixture".into(),
        }
    }
    #[test]
    fn project_tokens_cannot_be_replayed_by_another_window_or_guessed_from_paths() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("main.tex"), "Original").unwrap();
        let workspace = Workspace::default();
        let selected = workspace
            .register(inspect_project(root.path()).unwrap(), "first")
            .unwrap();
        assert!(
            workspace
                .activate(&selected.token, "second", settings(), "Ada")
                .is_err()
        );
        assert!(!root.path().join(".openlatex").exists());
        workspace
            .activate(&selected.token, "first", settings(), "Ada")
            .unwrap();
        assert!(workspace.session(&selected.token, "second").is_err());
        assert!(
            workspace
                .session(root.path().to_str().unwrap(), "first")
                .is_err()
        );
    }
    #[test]
    fn two_authorized_windows_share_the_same_live_root_session() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("main.tex"), "Original").unwrap();
        let workspace = Workspace::default();
        let first = workspace
            .register(inspect_project(root.path()).unwrap(), "first")
            .unwrap();
        workspace
            .activate(&first.token, "first", settings(), "Ada")
            .unwrap();
        let second = workspace
            .register(inspect_project(root.path()).unwrap(), "second")
            .unwrap();
        workspace
            .activate(&second.token, "second", settings(), "Ada")
            .unwrap();
        let a = workspace.session(&first.token, "first").unwrap();
        let b = workspace.session(&second.token, "second").unwrap();
        let id = a.files().unwrap().remove(0).id;
        a.edit(&id, 0, 0..8, "Shared work").unwrap();
        assert_eq!(b.read_file(&id).unwrap(), "Shared work");
    }
    #[test]
    fn failed_close_retains_accepted_work_and_project_authorization() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("main.tex"), "Original").unwrap();
        let workspace = Workspace::default();
        let selected = workspace
            .register(inspect_project(root.path()).unwrap(), "window")
            .unwrap();
        workspace
            .activate(&selected.token, "window", settings(), "Ada")
            .unwrap();
        let session = workspace.session(&selected.token, "window").unwrap();
        let id = session.files().unwrap().remove(0).id;
        session.edit(&id, 0, 0..8, "Pending work").unwrap();
        fs::write(root.path().join("main.tex"), "External work").unwrap();
        assert!(workspace.close(&selected.token, "window").is_err());
        assert_eq!(
            workspace
                .session(&selected.token, "window")
                .unwrap()
                .read_file(&id)
                .unwrap(),
            "Pending work"
        );
        assert_eq!(
            fs::read_to_string(root.path().join("main.tex")).unwrap(),
            "External work"
        );
    }
    #[cfg(unix)]
    #[test]
    fn replacing_the_selected_folder_does_not_authorize_its_replacement() {
        let parent = tempdir().unwrap();
        let root = parent.path().join("project");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("main.tex"), "Original").unwrap();
        let workspace = Workspace::default();
        let selected = workspace
            .register(inspect_project(&root).unwrap(), "window")
            .unwrap();
        fs::rename(&root, parent.path().join("moved")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("main.tex"), "Replacement").unwrap();
        assert!(
            workspace
                .activate(&selected.token, "window", settings(), "Ada")
                .is_err()
        );
        assert!(!root.join(".openlatex").exists());
    }
}
