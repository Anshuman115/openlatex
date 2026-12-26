use super::{
    FORMAT_VERSION, History, Manifest, ProjectOrigin, Revision, configure_database, database_error,
    filesystem, invalid_data, is_hex, is_reserved_component, new_identity,
};
use rusqlite::{Connection, OpenFlags, params};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use tempfile::{Builder, TempDir};

/// Selects which identity a prepared project snapshot records.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SnapshotIdentity {
    /// Keep the recorded project identity and manifest, as a complete backup must.
    Preserve,
    /// Record a fresh identity and the source project as its recorded origin.
    Independent,
}

/// Selects how much of the project a prepared snapshot materializes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SnapshotTree {
    /// Recreate the latest working tree from the frozen objects.
    Materialize,
    /// Freeze the database and objects only; the working tree was already verified.
    VerifyOnly,
}

/// A complete, verified project folder prepared in a private sibling directory.
///
/// The guard is declared before the directory so that a snapshot that is never published
/// restores cleanup permissions before the staging folder is removed.
pub(super) struct StagedSnapshot {
    directories: StagedDirectories,
    pub(super) directory: TempDir,
    pub(super) project_id: String,
    pub(super) latest: Revision,
    pub(super) objects: Vec<String>,
}

impl History {
    pub fn copy_project(&mut self, destination: &Path) -> io::Result<String> {
        self.recover_pending()?;
        self.copy_snapshot(destination, SnapshotIdentity::Independent)
    }

    /// Copies the latest revision into a new project folder published with a single rename.
    pub(super) fn copy_snapshot(
        &self,
        destination: &Path,
        identity: SnapshotIdentity,
    ) -> io::Result<String> {
        self.require_same_root()?;
        let destination = copy_destination(&self.root, destination)?;
        let parent_path = destination
            .parent()
            .ok_or_else(|| invalid_data("An independent copy requires a destination parent."))?;
        let parent = File::open(parent_path)?;
        let mut staged =
            self.stage_snapshot(parent_path, identity, SnapshotTree::Materialize, None)?;
        self.require_same_root()?;
        require_same_directory(&parent, parent_path)?;
        require_same_directory(
            &File::open(staged.directory.path())?,
            staged.directory.path(),
        )?;
        parent.sync_all()?;
        let project_id = staged.project_id.clone();
        let directory = staged.directory;
        publish_directory(&parent, directory.path(), &destination)?;
        staged.directories.published = true;
        let _ = directory.keep();
        parent.sync_all().map_err(|error| io::Error::new(
            error.kind(),
            format!("The complete copy was published at {}, but its directory durability could not be confirmed: {error}. Keep that folder and inspect it before retrying.", destination.display()),
        ))?;
        Ok(project_id)
    }

    /// Freezes the latest revision into a private sibling folder without publishing it.
    pub(super) fn stage_snapshot(
        &self,
        parent_path: &Path,
        identity: SnapshotIdentity,
        tree: SnapshotTree,
        cancel: Option<&AtomicBool>,
    ) -> io::Result<StagedSnapshot> {
        self.require_same_root()?;
        require_active(cancel)?;
        let latest = self
            .latest_revision()?
            .ok_or_else(|| invalid_data("A complete project copy requires a recorded revision."))?;
        self.verify_working_revision(&latest)?;
        let staging = Builder::new()
            .prefix(".openlatex-copy-")
            .tempdir_in(parent_path)?;
        let root = File::open(staging.path())?;
        set_mode(&root, 0o700)?;
        filesystem::create_directory(&root, Path::new(".openlatex"), 0o700)?;
        filesystem::create_directory(&root, Path::new(".openlatex/objects"), 0o700)?;
        let metadata = staging.path().join(".openlatex");
        let database_path = metadata.join("history.sqlite");
        let database_name = database_path
            .to_str()
            .ok_or_else(|| invalid_data("The copied history database path is not UTF-8."))?;
        self.database
            .execute("VACUUM INTO ?1", [database_name])
            .map_err(database_error)?;
        let database_file = File::open(&database_path)?;
        set_mode(&database_file, 0o600)?;
        let database = Connection::open_with_flags(
            &database_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(database_error)?;
        configure_database(&database)?;
        let pending: i64 = database
            .query_row("SELECT COUNT(*) FROM pending_restore", [], |row| row.get(0))
            .map_err(database_error)?;
        if pending != 0 {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "The recorded history has an unfinished restore; reopen the project to finish recovery before copying its history.",
            ));
        }
        let project_id = match identity {
            SnapshotIdentity::Preserve => {
                let identities: i64 = database
                    .query_row("SELECT COUNT(*) FROM project", [], |row| row.get(0))
                    .map_err(database_error)?;
                if identities != 1 {
                    return Err(invalid_data(
                        "The copied history has a damaged project identity.",
                    ));
                }
                let stored: String = database
                    .query_row("SELECT id FROM project", [], |row| row.get(0))
                    .map_err(database_error)?;
                if stored != self.project_id {
                    return Err(invalid_data(
                        "The copied history has a damaged project identity.",
                    ));
                }
                self.project_id.clone()
            }
            SnapshotIdentity::Independent => {
                let project_id = new_identity()?;
                let identities: i64 = database
                    .query_row("SELECT COUNT(*) FROM project", [], |row| row.get(0))
                    .map_err(database_error)?;
                if identities != 1
                    || database
                        .execute(
                            "UPDATE project SET id=?1 WHERE id=?2",
                            params![&project_id, &self.project_id],
                        )
                        .map_err(database_error)?
                        != 1
                {
                    return Err(invalid_data(
                        "The copied history has a damaged project identity.",
                    ));
                }
                project_id
            }
        };
        let objects = {
            let mut statement = database
                .prepare("SELECT DISTINCT object FROM files ORDER BY object")
                .map_err(database_error)?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(database_error)?;
            let mut objects = Vec::new();
            for hash in rows {
                let hash = hash.map_err(database_error)?;
                if !is_hex(&hash, 64) {
                    return Err(invalid_data("Damaged history object reference."));
                }
                objects.push(hash);
            }
            objects
        };
        for hash in &objects {
            require_active(cancel)?;
            let mut input = self.open_verified_object(hash)?;
            let mut output = private_file(&metadata.join("objects").join(hash))?;
            copy_verified(&mut input, &mut output, hash, cancel)?;
        }
        filesystem::open_entry(&root, Path::new(".openlatex/objects"))?.sync_all()?;
        database
            .close()
            .map_err(|(_, error)| database_error(error))?;
        database_file.sync_all()?;
        let manifest_path = metadata.join("manifest.json");
        let mut manifest_file = private_file(&manifest_path)?;
        match identity {
            SnapshotIdentity::Preserve => {
                let bytes = fs::read(self.metadata.join("manifest.json"))?;
                let manifest: Manifest = serde_json::from_slice(&bytes).map_err(invalid_data)?;
                if manifest.format_version != FORMAT_VERSION
                    || manifest.project_id != project_id
                    || manifest.origin.as_ref().is_some_and(|origin| {
                        !is_hex(&origin.project_id, 32) || origin.revision <= 0
                    })
                {
                    return Err(invalid_data(
                        "The project history manifest changed while the copy was prepared.",
                    ));
                }
                manifest_file.write_all(&bytes)?;
            }
            SnapshotIdentity::Independent => {
                let manifest = Manifest {
                    format_version: FORMAT_VERSION,
                    project_id: project_id.clone(),
                    origin: Some(ProjectOrigin {
                        project_id: self.project_id.clone(),
                        revision: latest.number,
                    }),
                };
                serde_json::to_writer(&mut manifest_file, &manifest).map_err(invalid_data)?;
            }
        }
        manifest_file.sync_all()?;

        let mut directories = StagedDirectories::default();
        if tree == SnapshotTree::Materialize {
            let mut ordered: Vec<_> = latest.directories.iter().collect();
            ordered.sort_by_key(|directory| Path::new(&directory.path).components().count());
            for directory in ordered {
                require_active(cancel)?;
                filesystem::create_directory(&root, Path::new(&directory.path), 0o700)?;
                directories.entries.push((
                    filesystem::open_entry(&root, Path::new(&directory.path))?,
                    directory.mode,
                ));
            }
            for file in &latest.files {
                require_active(cancel)?;
                let relative = Path::new(".openlatex").join("objects").join(&file.object);
                let mut object = filesystem::open_entry(&root, &relative)?;
                let temporary = format!(".openlatex-write-copy-{}", file.id);
                filesystem::publish_file(
                    &root,
                    Path::new(&file.path),
                    &mut object,
                    &temporary,
                    None,
                    &file.object,
                    file.mode,
                )?;
            }
            for (directory, mode) in directories.entries.iter().rev() {
                set_mode(directory, *mode)?;
                directory.sync_all()?;
            }
        }
        filesystem::open_entry(&root, Path::new(".openlatex"))?.sync_all()?;
        root.sync_all()?;
        let copied = History::open(staging.path())?;
        let copied_latest = copied.latest_revision()?;
        if copied.project_id() != project_id || copied_latest.as_ref() != Some(&latest) {
            return Err(invalid_data(
                "The copied history does not match the selected revision.",
            ));
        }
        let numbers: Vec<i64> = {
            let mut statement = copied
                .database
                .prepare("SELECT number FROM revisions ORDER BY number")
                .map_err(database_error)?;
            statement
                .query_map([], |row| row.get(0))
                .map_err(database_error)?
                .collect::<Result<_, _>>()
                .map_err(database_error)?
        };
        let mut last_number = None;
        let mut verified = BTreeSet::new();
        for number in numbers {
            let revision = copied.revision(number)?;
            for file in &revision.files {
                if verified.insert(file.object.clone()) {
                    copied.open_verified_object(&file.object)?;
                }
            }
            last_number = Some(revision.number);
        }
        if last_number != Some(latest.number) {
            return Err(invalid_data(
                "The copied history does not match the selected revision.",
            ));
        }
        if tree == SnapshotTree::Materialize {
            copied.verify_working_revision(&latest)?;
        }
        copied._writer_lock.sync_all()?;
        drop(copied);
        database_file.sync_all()?;
        filesystem::open_entry(&root, Path::new(".openlatex"))?.sync_all()?;
        root.sync_all()?;
        Ok(StagedSnapshot {
            directories,
            directory: staging,
            project_id,
            latest,
            objects,
        })
    }
}

fn copy_destination(source: &Path, destination: &Path) -> io::Result<PathBuf> {
    let name = destination
        .file_name()
        .ok_or_else(|| invalid_data("An independent copy requires a destination folder name."))?;
    if Path::new(name).components().count() != 1
        || !matches!(
            Path::new(name).components().next(),
            Some(Component::Normal(_))
        )
        || is_reserved_component(name)
    {
        return Err(invalid_data(
            "The independent copy destination name is reserved or invalid.",
        ));
    }
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let parent = parent.canonicalize()?;
    if !parent.is_dir() {
        return Err(invalid_data(
            "The independent copy destination parent is not a folder.",
        ));
    }
    let destination = parent.join(name);
    if destination.starts_with(source) || source.starts_with(&destination) {
        return Err(invalid_data(
            "An independent copy must be outside the original project tree.",
        ));
    }
    match destination.symlink_metadata() {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "The independent copy destination already exists.",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(destination),
        Err(error) => Err(error),
    }
}

pub(super) fn private_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(unsupported())
    }
}

fn copy_verified(
    input: &mut File,
    output: &mut File,
    hash: &str,
    cancel: Option<&AtomicBool>,
) -> io::Result<()> {
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 65536];
    loop {
        require_active(cancel)?;
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
    }
    if format!("{:x}", digest.finalize()) != hash {
        return Err(invalid_data(
            "A history object changed while the complete copy was written.",
        ));
    }
    output.sync_all()
}

fn require_active(cancel: Option<&AtomicBool>) -> io::Result<()> {
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "The complete project copy was cancelled.",
        ));
    }
    Ok(())
}

pub(super) struct StagedDirectories {
    pub(super) entries: Vec<(File, u32)>,
    pub(super) published: bool,
}

impl Default for StagedDirectories {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            published: false,
        }
    }
}

impl Drop for StagedDirectories {
    fn drop(&mut self) {
        if !self.published {
            for (directory, _) in &self.entries {
                let _ = set_mode(directory, 0o700);
            }
        }
    }
}

#[cfg(unix)]
pub(super) fn set_mode(file: &File, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
pub(super) fn set_mode(_file: &File, _mode: u32) -> io::Result<()> {
    Err(unsupported())
}

#[cfg(unix)]
pub(super) fn require_same_directory(opened: &File, path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let expected = opened.metadata()?;
    let actual = fs::symlink_metadata(path)?;
    if !actual.is_dir()
        || actual.file_type().is_symlink()
        || expected.dev() != actual.dev()
        || expected.ino() != actual.ino()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "A staged project folder was replaced or moved while it was prepared.",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn require_same_directory(_opened: &File, _path: &Path) -> io::Result<()> {
    Err(unsupported())
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "Complete project copies require qualified directory identity and atomic no-replace rename support.",
    )
}

#[cfg(unix)]
pub(super) fn publish_directory(parent: &File, from: &Path, to: &Path) -> io::Result<()> {
    use std::{
        ffi::CString,
        os::{fd::AsRawFd, unix::ffi::OsStrExt},
    };
    let name = |path: &Path| -> io::Result<CString> {
        let name = path
            .file_name()
            .ok_or_else(|| invalid_data("Missing copy folder name."))?;
        CString::new(name.as_bytes()).map_err(invalid_data)
    };
    let from = name(from)?;
    let to = name(to)?;
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(
            parent.as_raw_fd(),
            from.as_ptr(),
            parent.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            parent.as_raw_fd(),
            from.as_ptr(),
            parent.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (parent, from, to);
        return Err(unsupported());
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if matches!(
            error.raw_os_error(),
            Some(libc::ENOSYS | libc::EINVAL | libc::ENOTSUP)
        ) {
            return Err(unsupported());
        }
        Err(error)
    }
}

#[cfg(not(unix))]
pub(super) fn publish_directory(_parent: &File, _from: &Path, _to: &Path) -> io::Result<()> {
    Err(unsupported())
}
