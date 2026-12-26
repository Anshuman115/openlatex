pub mod import;

use serde::Serialize;
use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Debug, Serialize)]
pub struct ProjectSummary {
    pub name: String,
    pub root: PathBuf,
    pub entries: Vec<ProjectEntry>,
}

#[derive(Debug, Serialize)]
pub struct ProjectEntry {
    pub path: PathBuf,
    pub kind: EntryKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    File,
    Directory,
    Symlink,
}

pub fn inspect_project(folder: &Path) -> io::Result<ProjectSummary> {
    let root = folder.canonicalize()?;
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Choose a project folder, not a file.",
        ));
    }
    require_utf8(&root)?;
    let name = root
        .file_name()
        .unwrap_or(root.as_os_str())
        .to_str()
        .ok_or_else(invalid_path_encoding)?
        .to_owned();
    let mut entries: Vec<ProjectEntry> = Vec::new();
    let mut pending: Vec<Option<usize>> = vec![None];

    while let Some(parent) = pending.pop() {
        let child_directory = parent.map(|index| root.join(&entries[index].path));
        let directory = child_directory.as_deref().unwrap_or(&root);
        if fs::symlink_metadata(directory)?.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "A project folder changed into a symbolic link. Open the project again.",
            ));
        }
        let resolved = directory.canonicalize()?;
        if !resolved.starts_with(&root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "A project folder resolves outside the selected project.",
            ));
        }

        for item in fs::read_dir(resolved)? {
            let item = item?;
            let file_name = item.file_name();
            if is_history_metadata(&file_name) {
                continue;
            }
            let path = match parent {
                Some(index) => entries[index].path.join(file_name),
                None => PathBuf::from(file_name),
            };
            require_utf8(&path)?;
            let file_type = item.file_type()?;
            let kind = if file_type.is_symlink() {
                EntryKind::Symlink
            } else if file_type.is_dir() {
                EntryKind::Directory
            } else if file_type.is_file() {
                EntryKind::File
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("Unsupported project entry: {}", path.display()),
                ));
            };
            if kind == EntryKind::Directory {
                pending.push(Some(entries.len()));
            }
            entries.push(ProjectEntry { path, kind });
        }
    }

    entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    Ok(ProjectSummary {
        name,
        root,
        entries,
    })
}

fn require_utf8(path: &Path) -> io::Result<()> {
    path.to_str().map(|_| ()).ok_or_else(invalid_path_encoding)
}

fn is_history_metadata(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".openlatex")
    })
}

fn invalid_path_encoding() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "The project contains a path that is not valid UTF-8.",
    )
}

#[cfg(test)]
mod tests {
    use super::{EntryKind, inspect_project};
    use std::{fs, io, path::PathBuf};
    use tempfile::tempdir;

    #[test]
    fn lists_project_files_without_exposing_git_or_recovery_metadata() {
        let project = tempdir().unwrap();
        fs::create_dir(project.path().join("chapters")).unwrap();
        fs::create_dir(project.path().join(".git")).unwrap();
        fs::create_dir(project.path().join(".openlatex")).unwrap();
        fs::write(project.path().join("main.tex"), "Main").unwrap();
        fs::write(project.path().join("chapters/intro.tex"), "Introduction").unwrap();
        fs::write(
            project.path().join(".git/config"),
            "private repository metadata",
        )
        .unwrap();
        fs::write(
            project.path().join(".openlatex/history.sqlite"),
            "deleted text",
        )
        .unwrap();

        let summary = inspect_project(project.path()).unwrap();
        let entries: Vec<_> = summary
            .entries
            .iter()
            .map(|entry| (&entry.path, entry.kind))
            .collect();
        assert_eq!(
            entries,
            vec![
                (&PathBuf::from("chapters"), EntryKind::Directory),
                (&PathBuf::from("chapters/intro.tex"), EntryKind::File),
                (&PathBuf::from("main.tex"), EntryKind::File),
            ]
        );
    }

    #[test]
    fn opening_a_project_preserves_source_bytes_and_location() {
        let project = tempdir().unwrap();
        let source = b"\\documentclass{article}\r\n% Preserve this comment\r\n";
        let file = project.path().join("main.tex");
        fs::write(&file, source).unwrap();

        let summary = inspect_project(project.path()).unwrap();
        assert_eq!(summary.root, project.path().canonicalize().unwrap());
        assert_eq!(fs::read(&file).unwrap(), source);
    }

    #[test]
    fn preserves_unicode_file_names() {
        let project = tempdir().unwrap();
        fs::write(project.path().join("章.tex"), "Chapter").unwrap();

        let summary = inspect_project(project.path()).unwrap();
        assert_eq!(summary.entries[0].path, PathBuf::from("章.tex"));
        assert_eq!(summary.entries[0].kind, EntryKind::File);
    }

    #[test]
    fn rejects_a_regular_file_as_a_project_root() {
        let project = tempdir().unwrap();
        let file = project.path().join("main.tex");
        fs::write(&file, "Document").unwrap();

        let error = inspect_project(&file).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn reports_a_missing_project_without_creating_it() {
        let parent = tempdir().unwrap();
        let missing = parent.path().join("missing");

        let error = inspect_project(&missing).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!missing.exists());
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_symbolic_links_outside_the_project() {
        let project = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::write(
            outside.path().join("secret.tex"),
            "Not part of this project",
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), project.path().join("escape")).unwrap();

        let summary = inspect_project(project.path()).unwrap();
        assert_eq!(summary.entries.len(), 1);
        assert_eq!(summary.entries[0].path, PathBuf::from("escape"));
        assert_eq!(summary.entries[0].kind, EntryKind::Symlink);
    }
}
