mod backup;
mod checkpoint;
mod copy;
mod export;
mod filesystem;
mod registry;
mod session;
mod timeline;
mod transaction;
mod tree;

#[cfg(test)]
mod fault_tests;
#[cfg(test)]
mod session_fault_tests;

pub use backup::restore_backup_zip;
pub use checkpoint::{CheckpointFile, FlushReason};
pub use registry::SessionRegistry;
pub use session::{
    DocumentView, EditOrigin, EditingSession, FormatEdit, FormatRange, HistoricalPreview,
    NodeBatch, NodeEdit, NodeReplacement, SaveState, SessionInfo,
};
pub use timeline::{
    DirectoryChange, DirectoryVersion, FileChange, FileVersion, HistoricalFile, MAX_TIMELINE_LIMIT,
    NamedCheckpoint, RevisionComparison, SettingsChange, TimelineEntry, TimelinePage,
    TimelineQuery,
};
pub use tree::{
    MAX_ASSET_BYTES, MAX_REFERENCE_SCAN_BYTES, RestoredFile, SourceReference, TreeChange,
};

use openlatex_project::{EntryKind, inspect_project};
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const FORMAT_VERSION: u32 = 1;
const APPLICATION_ID: i64 = 0x4f4c5458;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectSettings {
    pub root_file: String,
    pub engine: String,
    pub runtime: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotFile {
    pub id: String,
    pub path: String,
    pub object: String,
    pub mode: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotDirectory {
    pub id: String,
    pub path: String,
    pub mode: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub number: i64,
    pub actor: String,
    pub label: Option<String>,
    pub created_millis: i64,
    pub settings: ProjectSettings,
    pub event_type: String,
    pub files: Vec<SnapshotFile>,
    pub directories: Vec<SnapshotDirectory>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    format_version: u32,
    project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<ProjectOrigin>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectOrigin {
    project_id: String,
    revision: i64,
}

pub struct History {
    root: PathBuf,
    metadata: PathBuf,
    project_id: String,
    database: Connection,
    _writer_lock: File,
    root_directory: File,
}

impl History {
    pub fn create(root: &Path) -> io::Result<Self> {
        let root = inspect_project(root)?.root;
        let metadata = root.join(".openlatex");
        fs::create_dir(&metadata)?;
        let writer_lock = lock_writer(&metadata)?;
        fs::create_dir(metadata.join("objects"))?;
        let project_id = new_identity()?;
        let manifest = Manifest {
            format_version: FORMAT_VERSION,
            project_id: project_id.clone(),
            origin: None,
        };
        let mut manifest_file = File::create_new(metadata.join("manifest.json"))?;
        serde_json::to_writer(&mut manifest_file, &manifest).map_err(invalid_data)?;
        manifest_file.sync_all()?;
        let database = Connection::open_with_flags(
            metadata.join("history.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(database_error)?;
        configure_database(&database)?;
        database
            .execute_batch(
                "BEGIN IMMEDIATE;
             PRAGMA application_id = 1330402392;
             PRAGMA user_version = 1;
             CREATE TABLE project (id TEXT PRIMARY KEY NOT NULL);
             CREATE TABLE revisions (
                 number INTEGER PRIMARY KEY,
                 actor TEXT NOT NULL,
                 label TEXT,
                 created_millis INTEGER NOT NULL,
                 settings TEXT NOT NULL,
                 event_type TEXT NOT NULL
             );
             CREATE TABLE files (
                 revision INTEGER NOT NULL REFERENCES revisions(number),
                 id TEXT NOT NULL,
                 path TEXT NOT NULL,
                 object TEXT NOT NULL,
                 mode INTEGER NOT NULL,
                 PRIMARY KEY (revision, id),
                 UNIQUE (revision, path)
             );
             CREATE TABLE directories (
                 revision INTEGER NOT NULL REFERENCES revisions(number),
                 id TEXT NOT NULL,
                 path TEXT NOT NULL,
                 mode INTEGER NOT NULL,
                 PRIMARY KEY (revision, id),
                 UNIQUE (revision, path)
             );
             CREATE TABLE pending_restore (
                 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                 revision INTEGER NOT NULL REFERENCES revisions(number),
                 baseline INTEGER NOT NULL REFERENCES revisions(number),
                 token TEXT NOT NULL
             );
             COMMIT;",
            )
            .map_err(database_error)?;
        database
            .execute("INSERT INTO project (id) VALUES (?1)", [&project_id])
            .map_err(database_error)?;
        File::open(&metadata)?.sync_all()?;
        File::open(&root)?.sync_all()?;
        let root_directory = File::open(&root)?;
        Ok(Self {
            root,
            metadata,
            project_id,
            database,
            _writer_lock: writer_lock,
            root_directory,
        })
    }

    pub fn open(root: &Path) -> io::Result<Self> {
        let root = inspect_project(root)?.root;
        let metadata = root.join(".openlatex");
        require_kind(&metadata, true)?;
        require_kind(&metadata.join("manifest.json"), false)?;
        let manifest: Manifest =
            serde_json::from_reader(File::open(metadata.join("manifest.json"))?)
                .map_err(invalid_data)?;
        if manifest.format_version != FORMAT_VERSION
            || !is_hex(&manifest.project_id, 32)
            || manifest
                .origin
                .as_ref()
                .is_some_and(|origin| !is_hex(&origin.project_id, 32) || origin.revision <= 0)
        {
            return Err(invalid_data(
                "Unsupported or damaged project history manifest.",
            ));
        }
        require_kind(&metadata.join("objects"), true)?;
        require_kind(&metadata.join("history.sqlite"), false)?;
        for sidecar in [
            "history.sqlite-journal",
            "history.sqlite-wal",
            "history.sqlite-shm",
        ] {
            if metadata.join(sidecar).symlink_metadata().is_ok() {
                require_kind(&metadata.join(sidecar), false)?;
            }
        }
        let writer_lock = lock_writer(&metadata)?;
        let database = Connection::open_with_flags(
            metadata.join("history.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(database_error)?;
        let application_id: i64 = database
            .pragma_query_value(None, "application_id", |row| row.get(0))
            .map_err(database_error)?;
        let version: u32 = database
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(database_error)?;
        if application_id != APPLICATION_ID || version != FORMAT_VERSION {
            return Err(invalid_data("Unsupported or damaged history database."));
        }
        verify_schema(&database)?;
        let stored_id: String = database
            .query_row("SELECT id FROM project", [], |row| row.get(0))
            .map_err(database_error)?;
        if stored_id != manifest.project_id {
            return Err(invalid_data(
                "Project manifest and history database identities differ.",
            ));
        }
        configure_database(&database)?;
        let root_directory = File::open(&root)?;
        let mut history = Self {
            root,
            metadata,
            project_id: manifest.project_id,
            database,
            _writer_lock: writer_lock,
            root_directory,
        };
        history.recover_pending()?;
        Ok(history)
    }

    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    pub fn capture(
        &mut self,
        settings: &ProjectSettings,
        actor: &str,
        label: Option<&str>,
    ) -> io::Result<i64> {
        self.recover_pending()?;
        self.require_same_root()?;
        validate_path(&settings.root_file)?;
        if !matches!(
            settings.engine.as_str(),
            "pdflatex" | "xelatex" | "lualatex"
        ) || settings.runtime.is_empty()
            || actor.is_empty()
        {
            return Err(invalid_data(
                "A named actor, supported engine, and runtime are required.",
            ));
        }
        let previous = self
            .database
            .query_row("SELECT MAX(number) FROM revisions", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .map_err(database_error)?;
        let (identities, directory_identities): (
            BTreeMap<String, String>,
            BTreeMap<String, String>,
        ) = if let Some(number) = previous {
            let Revision {
                files, directories, ..
            } = self.revision(number)?;
            (
                files.into_iter().map(|file| (file.path, file.id)).collect(),
                directories
                    .into_iter()
                    .map(|directory| (directory.path, directory.id))
                    .collect(),
            )
        } else {
            (BTreeMap::new(), BTreeMap::new())
        };
        let summary = inspect_project(&self.root)?;
        if summary
            .entries
            .iter()
            .any(|entry| entry.kind == EntryKind::Symlink)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "History does not follow source symbolic links.",
            ));
        }
        let mut files: Vec<SnapshotFile> = Vec::new();
        let mut directories: Vec<SnapshotDirectory> = Vec::new();
        let mut buffer = [0_u8; 65536];
        for entry in summary.entries {
            let path = entry
                .path
                .to_str()
                .ok_or_else(|| invalid_data("Source path is not UTF-8."))?
                .to_owned();
            match entry.kind {
                EntryKind::File => {
                    validate_path(&path)?;
                    let mut input = open_relative(&self.root_directory, &self.root, &entry.path)?;
                    let mode = permission_mode(&input.metadata()?)?;
                    let mut object =
                        tempfile::NamedTempFile::new_in(self.metadata.join("objects"))?;
                    let mut digest = Sha256::new();
                    loop {
                        let length = input.read(&mut buffer)?;
                        if length == 0 {
                            break;
                        }
                        digest.update(&buffer[..length]);
                        object.write_all(&buffer[..length])?;
                    }
                    object.as_file().sync_all()?;
                    #[cfg(test)]
                    fault_tests::boundary("capture.object-synced")?;
                    let hash = format!("{:x}", digest.finalize());
                    match object.persist_noclobber(self.metadata.join("objects").join(&hash)) {
                        Ok(_) => {}
                        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                            self.open_verified_object(&hash)?;
                        }
                        Err(error) => return Err(error.error),
                    }
                    #[cfg(test)]
                    fault_tests::boundary("capture.object-published")?;
                    files.push(SnapshotFile {
                        id: match identities.get(&path) {
                            Some(id) => id.clone(),
                            None => new_identity()?,
                        },
                        path,
                        object: hash,
                        mode,
                    });
                }
                EntryKind::Directory => {
                    validate_path(&path)?;
                    let directory = filesystem::open_entry(&self.root_directory, &entry.path)?;
                    let metadata = directory.metadata()?;
                    if !metadata.is_dir() {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "A project folder changed while history was capturing it; capture the project again.",
                        ));
                    }
                    directories.push(SnapshotDirectory {
                        id: match directory_identities.get(&path) {
                            Some(id) => id.clone(),
                            None => new_identity()?,
                        },
                        path,
                        mode: permission_mode(&metadata)?,
                    });
                }
                EntryKind::Symlink => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "History does not follow source symbolic links.",
                    ));
                }
            }
        }
        File::open(self.metadata.join("objects"))?.sync_all()?;
        #[cfg(test)]
        fault_tests::boundary("capture.objects-synced")?;
        let created_millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis();
        let created_millis = i64::try_from(created_millis).map_err(invalid_data)?;
        let settings = serde_json::to_string(settings).map_err(invalid_data)?;
        self.require_same_root()?;
        let transaction = self.database.transaction().map_err(database_error)?;
        transaction
            .execute(
                "INSERT INTO revisions (actor,label,created_millis,settings,event_type) VALUES (?1,?2,?3,?4,'snapshot')",
                params![actor, label, created_millis, settings],
            )
            .map_err(database_error)?;
        let number = transaction.last_insert_rowid();
        {
            let mut insert = transaction
                .prepare("INSERT INTO files (revision,id,path,object,mode) VALUES (?1,?2,?3,?4,?5)")
                .map_err(database_error)?;
            for file in files {
                insert
                    .execute(params![number, file.id, file.path, file.object, file.mode])
                    .map_err(database_error)?;
            }
            let mut insert = transaction
                .prepare("INSERT INTO directories (revision,id,path,mode) VALUES (?1,?2,?3,?4)")
                .map_err(database_error)?;
            for directory in directories {
                insert
                    .execute(params![
                        number,
                        directory.id,
                        directory.path,
                        directory.mode
                    ])
                    .map_err(database_error)?;
            }
        }
        #[cfg(test)]
        fault_tests::boundary("capture.before-commit")?;
        transaction.commit().map_err(database_error)?;
        #[cfg(test)]
        fault_tests::boundary("capture.after-commit")?;
        Ok(number)
    }

    pub fn revision(&self, number: i64) -> io::Result<Revision> {
        let mut revision = self
            .database
            .query_row(
                "SELECT actor,label,created_millis,settings,event_type FROM revisions WHERE number=?1",
                [number],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .map_err(database_error)
            .and_then(|(actor, label, created_millis, settings, event_type)| {
                if !EVENT_TYPES.contains(&event_type.as_str()) {
                    return Err(invalid_data("Damaged history revision event type."));
                }
                Ok(Revision {
                    number,
                    actor,
                    label,
                    created_millis,
                    settings: serde_json::from_str(&settings).map_err(invalid_data)?,
                    event_type,
                    files: Vec::new(),
                    directories: Vec::new(),
                })
            })?;
        let mut statement = self
            .database
            .prepare("SELECT id,path,object,mode FROM files WHERE revision=?1 ORDER BY path")
            .map_err(database_error)?;
        let files = statement
            .query_map([number], |row| {
                Ok(SnapshotFile {
                    id: row.get(0)?,
                    path: row.get(1)?,
                    object: row.get(2)?,
                    mode: row.get(3)?,
                })
            })
            .map_err(database_error)?;
        for file in files {
            let file = file.map_err(database_error)?;
            validate_path(&file.path)?;
            if !is_hex(&file.id, 32) || !is_hex(&file.object, 64) {
                return Err(invalid_data(
                    "Damaged historical file identity or object reference.",
                ));
            }
            if file.mode > 0o777 {
                return Err(invalid_data("Damaged historical file permission mode."));
            }
            revision.files.push(file);
        }
        let mut statement = self
            .database
            .prepare("SELECT id,path,mode FROM directories WHERE revision=?1 ORDER BY path")
            .map_err(database_error)?;
        let directories = statement
            .query_map([number], |row| {
                Ok(SnapshotDirectory {
                    id: row.get(0)?,
                    path: row.get(1)?,
                    mode: row.get(2)?,
                })
            })
            .map_err(database_error)?;
        for directory in directories {
            let directory = directory.map_err(database_error)?;
            validate_path(&directory.path)?;
            if !is_hex(&directory.id, 32) {
                return Err(invalid_data("Damaged historical directory identity."));
            }
            if directory.mode > 0o777 {
                return Err(invalid_data(
                    "Damaged historical directory permission mode.",
                ));
            }
            revision.directories.push(directory);
        }
        Ok(revision)
    }

    pub fn read_object(&self, hash: &str) -> io::Result<Vec<u8>> {
        let mut file = self.open_verified_object(hash)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    #[cfg(unix)]
    pub(crate) fn require_same_root(&self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let opened = self.root_directory.metadata()?;
        let current = fs::symlink_metadata(&self.root)?;
        if !opened.is_dir()
            || current.file_type().is_symlink()
            || !current.is_dir()
            || opened.dev() != current.dev()
            || opened.ino() != current.ino()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "The project folder was replaced or moved while its history was open; reopen the project, then capture or restore again.",
            ));
        }
        Ok(())
    }

    #[cfg(not(unix))]
    pub(crate) fn require_same_root(&self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Project root identity checks have not been qualified on this platform.",
        ))
    }
}

fn configure_database(database: &Connection) -> io::Result<()> {
    database.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA journal_mode=DELETE; PRAGMA synchronous=EXTRA; PRAGMA fullfsync=ON;").map_err(database_error)
}

fn lock_writer(metadata: &Path) -> io::Result<File> {
    let path = metadata.join("writer.lock");
    if path.symlink_metadata().is_ok() {
        require_kind(&path, false)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "Project is already in use by another process; close it there before opening another writer.",
        ),
        std::fs::TryLockError::Error(error) => error,
    })?;
    Ok(file)
}

fn require_kind(path: &Path, directory: bool) -> io::Result<()> {
    let kind = path.symlink_metadata()?.file_type();
    if kind.is_symlink() || (directory && !kind.is_dir()) || (!directory && !kind.is_file()) {
        return Err(invalid_data(
            "History metadata contains an unsupported path type.",
        ));
    }
    Ok(())
}

fn validate_path(path: &str) -> io::Result<()> {
    let path = Path::new(path);
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        || path
            .components()
            .any(|component| is_reserved_component(component.as_os_str()))
    {
        return Err(invalid_data(
            "History paths must be relative source paths outside reserved metadata.",
        ));
    }
    Ok(())
}

fn is_reserved_component(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return true;
    };
    if name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".openlatex") {
        return true;
    }
    let name = name.to_ascii_lowercase();
    name.starts_with(".openlatex-write-") || name.starts_with(".openlatex-remove-")
}

const EVENT_TYPES: &[&str] = &[
    "snapshot",
    "restore",
    "autosave",
    "save",
    "file_switch",
    "close",
    "create_file",
    "create_directory",
    "rename",
    "delete",
    "asset",
    "settings",
    "restore_file",
];
const REVISION_COLUMNS: &[&str] = &[
    "number",
    "actor",
    "label",
    "created_millis",
    "settings",
    "event_type",
];
const FILE_COLUMNS: &[&str] = &["revision", "id", "path", "object", "mode"];
const DIRECTORY_COLUMNS: &[&str] = &["revision", "id", "path", "mode"];

fn verify_schema(database: &Connection) -> io::Result<()> {
    for (table, expected) in [
        ("revisions", REVISION_COLUMNS),
        ("files", FILE_COLUMNS),
        ("directories", DIRECTORY_COLUMNS),
    ] {
        let sql = format!("SELECT name FROM pragma_table_info('{table}') ORDER BY cid");
        let mut statement = database.prepare(&sql).map_err(database_error)?;
        let columns: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .map_err(database_error)?
            .collect::<Result<_, _>>()
            .map_err(database_error)?;
        if !columns
            .iter()
            .map(String::as_str)
            .eq(expected.iter().copied())
        {
            return Err(invalid_data(
                "Unsupported or damaged history database schema.",
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn permission_mode(metadata: &fs::Metadata) -> io::Result<u32> {
    use std::os::unix::fs::MetadataExt;
    Ok(metadata.mode() & 0o777)
}

#[cfg(not(unix))]
fn permission_mode(_metadata: &fs::Metadata) -> io::Result<u32> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Source permission capture has not been qualified on this platform.",
    ))
}

fn new_identity() -> io::Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    let mut identity = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write;
        write!(&mut identity, "{byte:02x}").map_err(io::Error::other)?;
    }
    Ok(identity)
}

fn is_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn open_relative(root: &File, _root_path: &Path, relative: &Path) -> io::Result<File> {
    let file = filesystem::open_entry(root, relative)?;
    if !file.metadata()?.is_file() {
        return Err(invalid_data("Source entry is not a regular file."));
    }
    Ok(file)
}

fn invalid_data(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

fn database_error(error: rusqlite::Error) -> io::Error {
    io::Error::other(error)
}
