use super::copy::{
    SnapshotIdentity, SnapshotTree, StagedDirectories, private_file, publish_directory,
    require_same_directory, set_mode,
};
use super::{
    APPLICATION_ID, FORMAT_VERSION, History, Manifest, database_error, filesystem, invalid_data,
    is_hex, is_reserved_component, validate_path, verify_schema,
};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use tempfile::Builder;
use zip::{CompressionMethod, DateTime, System, ZipArchive, ZipWriter, write::SimpleFileOptions};

/// Reserved root descriptor for the complete-backup format.
const DESCRIPTOR_NAME: &str = ".openlatex-backup.json";
const DESCRIPTOR_VERSION: u32 = 1;
const ARCHIVE_STAGING_PREFIX: &str = ".openlatex-backup-archive-";
const RESTORE_STAGING_PREFIX: &str = ".openlatex-backup-restore-";
const BUFFER_SIZE: usize = 65536;
const MAX_ENTRIES: u64 = 200_000;
const MAX_TOTAL_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_PATH_DEPTH: usize = 64;
const MAX_COMPRESSION_RATIO: u64 = 1_000;
const MAX_DESCRIPTOR_BYTES: u64 = 64 * 1024 * 1024;

/// Typed, portable manifest stored at the archive root.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BackupDescriptor {
    format_version: u32,
    project_id: String,
    latest_revision: i64,
    entries: Vec<BackupEntry>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BackupEntry {
    path: String,
    kind: BackupKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    mode: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum BackupKind {
    File,
    Directory,
}

impl History {
    /// Writes a complete, verified backup of the recorded history and current source tree.
    ///
    /// The database is frozen with `VACUUM INTO`, every object retained by any revision is
    /// copied into a private staged snapshot, and the archive is written only from that frozen
    /// copy, so later edits and captures cannot make the backup inconsistent.
    pub fn export_backup_zip(&self, destination: &Path, cancel: &AtomicBool) -> io::Result<()> {
        self.require_same_root()?;
        require_active(cancel, "complete backup export")?;
        let destination = backup_destination(&self.root, destination)?;
        let parent_path = destination
            .parent()
            .ok_or_else(|| invalid_data("A complete backup requires a destination folder."))?;
        let parent = File::open(parent_path)?;
        require_same_directory(&parent, parent_path)?;
        let staged = self.stage_snapshot(
            parent_path,
            SnapshotIdentity::Preserve,
            SnapshotTree::VerifyOnly,
            Some(cancel),
        )?;
        require_active(cancel, "complete backup export")?;
        let entries = export_plan(&staged)?;
        let mut archive_file = Builder::new()
            .prefix(ARCHIVE_STAGING_PREFIX)
            .suffix(".zip")
            .tempfile_in(parent_path)?;
        write_backup_archive(archive_file.as_file_mut(), &staged, &entries, cancel)?;
        verify_written_archive(archive_file.path(), &staged, &entries)?;
        self.require_same_root()?;
        require_same_directory(&parent, parent_path)?;
        require_active(cancel, "complete backup export")?;
        if let Err(error) = archive_file.persist_noclobber(&destination) {
            return Err(error.error);
        }
        parent.sync_all().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "The complete backup was published at {}, but its folder durability could not be confirmed: {error}. Inspect that archive before retrying.",
                    destination.display()
                ),
            )
        })
    }
}

struct ExportEntry {
    path: String,
    kind: BackupKind,
    mode: u32,
    source: Option<PathBuf>,
    expected: Option<String>,
    size: u64,
}

impl ExportEntry {
    fn directory(path: String, mode: u32) -> Self {
        Self {
            path,
            kind: BackupKind::Directory,
            mode,
            source: None,
            expected: None,
            size: 0,
        }
    }

    fn file(path: String, mode: u32, source: PathBuf, expected: Option<String>, size: u64) -> Self {
        Self {
            path,
            kind: BackupKind::File,
            mode,
            source: Some(source),
            expected,
            size,
        }
    }
}

fn export_plan(staged: &super::copy::StagedSnapshot) -> io::Result<Vec<ExportEntry>> {
    let root = staged.directory.path();
    let metadata = root.join(".openlatex");
    let objects = metadata.join("objects");
    let database_path = metadata.join("history.sqlite");
    let database_size = fs::metadata(&database_path)?.len();
    let manifest_path = metadata.join("manifest.json");
    let manifest_size = fs::metadata(&manifest_path)?.len();
    let mut entries = vec![
        ExportEntry::directory(".openlatex".into(), 0o700),
        ExportEntry::directory(".openlatex/objects".into(), 0o700),
        ExportEntry::file(
            ".openlatex/history.sqlite".into(),
            0o600,
            database_path,
            None,
            database_size,
        ),
        ExportEntry::file(
            ".openlatex/manifest.json".into(),
            0o600,
            manifest_path,
            None,
            manifest_size,
        ),
    ];
    for object in &staged.objects {
        let path = objects.join(object);
        entries.push(ExportEntry::file(
            format!(".openlatex/objects/{object}"),
            0o600,
            path.clone(),
            Some(object.clone()),
            fs::metadata(&path)?.len(),
        ));
    }

    let mut tree_directory_paths = BTreeSet::new();
    for directory in &staged.latest.directories {
        if directory.path == DESCRIPTOR_NAME {
            return Err(invalid_data(
                "A project folder named .openlatex-backup.json must be renamed before a complete backup can be written.",
            ));
        }
        tree_directory_paths.insert(directory.path.as_str());
        entries.push(ExportEntry::directory(
            directory.path.clone(),
            directory.mode,
        ));
    }
    let mut tree_file_paths = BTreeSet::new();
    for file in &staged.latest.files {
        if file.path == DESCRIPTOR_NAME {
            return Err(invalid_data(
                "A project file named .openlatex-backup.json must be renamed before a complete backup can be written.",
            ));
        }
        if !tree_file_paths.insert(file.path.as_str()) {
            return Err(invalid_data(
                "The selected revision records the same source path twice.",
            ));
        }
        for ancestor in Path::new(&file.path).ancestors().skip(1) {
            let Some(ancestor) = ancestor.to_str() else {
                return Err(invalid_data("Source path is not UTF-8."));
            };
            if ancestor.is_empty() {
                continue;
            }
            if !tree_directory_paths.contains(ancestor) {
                return Err(invalid_data(format!(
                    "The selected revision stores {} beneath {ancestor}, which it does not record as a folder.",
                    file.path
                )));
            }
        }
        let object_path = objects.join(&file.object);
        entries.push(ExportEntry::file(
            file.path.clone(),
            file.mode,
            object_path.clone(),
            Some(file.object.clone()),
            fs::metadata(&object_path)?.len(),
        ));
    }
    let mut seen = BTreeSet::new();
    for entry in &entries {
        if !seen.insert(entry.path.as_str()) {
            return Err(invalid_data(format!(
                "The complete backup would contain {} more than once.",
                entry.path
            )));
        }
    }
    entries.sort_by(|left, right| {
        let left_depth = left.path.split('/').count();
        let right_depth = right.path.split('/').count();
        (left.kind == BackupKind::File, left_depth, &left.path).cmp(&(
            right.kind == BackupKind::File,
            right_depth,
            &right.path,
        ))
    });
    Ok(entries)
}

fn write_backup_archive(
    staging: &mut File,
    staged: &super::copy::StagedSnapshot,
    entries: &[ExportEntry],
    cancel: &AtomicBool,
) -> io::Result<()> {
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .system(System::Unix)
        .last_modified_time(DateTime::default());
    let mut descriptor_entries = Vec::with_capacity(entries.len());
    {
        let mut archive = ZipWriter::new(&mut *staging);
        for entry in entries
            .iter()
            .filter(|entry| entry.kind == BackupKind::Directory)
        {
            require_active(cancel, "complete backup export")?;
            archive
                .add_directory(entry.path.as_str(), options.unix_permissions(entry.mode))
                .map_err(zip_error)?;
            descriptor_entries.push(BackupEntry {
                path: entry.path.clone(),
                kind: BackupKind::Directory,
                sha256: None,
                size: None,
                mode: entry.mode,
            });
        }
        for entry in entries
            .iter()
            .filter(|entry| entry.kind == BackupKind::File)
        {
            require_active(cancel, "complete backup export")?;
            let source = entry
                .source
                .as_ref()
                .ok_or_else(|| invalid_data("A planned backup file has no source."))?;
            let mut input = File::open(source)?;
            archive
                .start_file(
                    entry.path.as_str(),
                    options
                        .unix_permissions(entry.mode)
                        .large_file(entry.size > u32::MAX as u64),
                )
                .map_err(zip_error)?;
            let (hash, written) = stream_entry(&mut input, &mut archive, cancel)?;
            if written != entry.size {
                return Err(invalid_data(format!(
                    "The staged copy of {} changed while the backup was written.",
                    entry.path
                )));
            }
            if let Some(expected) = &entry.expected
                && hash != *expected
            {
                return Err(invalid_data(
                    "A history object changed while the complete backup was written.",
                ));
            }
            descriptor_entries.push(BackupEntry {
                path: entry.path.clone(),
                kind: BackupKind::File,
                sha256: Some(hash),
                size: Some(written),
                mode: entry.mode,
            });
        }
        let descriptor = BackupDescriptor {
            format_version: DESCRIPTOR_VERSION,
            project_id: staged.project_id.clone(),
            latest_revision: staged.latest.number,
            entries: descriptor_entries,
        };
        archive
            .start_file(
                DESCRIPTOR_NAME,
                options.unix_permissions(0o600).large_file(true),
            )
            .map_err(zip_error)?;
        serde_json::to_writer(&mut archive, &descriptor).map_err(invalid_data)?;
        archive.finish().map_err(zip_error)?;
    }
    staging.sync_all()
}

fn stream_entry<R: Read, W: Write>(
    input: &mut R,
    output: &mut W,
    cancel: &AtomicBool,
) -> io::Result<(String, u64)> {
    let mut digest = Sha256::new();
    let mut written = 0_u64;
    let mut buffer = [0_u8; BUFFER_SIZE];
    loop {
        require_active(cancel, "complete backup export")?;
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
        written += count as u64;
    }
    Ok((format!("{:x}", digest.finalize()), written))
}

fn verify_written_archive(
    path: &Path,
    staged: &super::copy::StagedSnapshot,
    entries: &[ExportEntry],
) -> io::Result<()> {
    let mut archive = ZipArchive::new(File::open(path)?).map_err(zip_error)?;
    if archive.len() != entries.len() + 1 {
        return Err(invalid_data("The prepared backup archive is incomplete."));
    }
    let mut observed = BTreeSet::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(zip_error)?;
        let name = entry.name().map_err(zip_error)?.into_owned();
        if !observed.insert(name) {
            return Err(invalid_data(
                "The prepared backup archive contains duplicate entries.",
            ));
        }
    }
    let mut expected = BTreeSet::new();
    for entry in entries {
        expected.insert(match entry.kind {
            BackupKind::File => entry.path.clone(),
            BackupKind::Directory => format!("{}/", entry.path),
        });
    }
    expected.insert(DESCRIPTOR_NAME.to_owned());
    if observed != expected {
        return Err(invalid_data(
            "The prepared backup archive does not match the frozen project snapshot.",
        ));
    }
    let descriptor: BackupDescriptor = {
        let entry = archive.by_name(DESCRIPTOR_NAME).map_err(zip_error)?;
        serde_json::from_reader(entry).map_err(invalid_data)?
    };
    if descriptor.format_version != DESCRIPTOR_VERSION
        || descriptor.project_id != staged.project_id
        || descriptor.latest_revision != staged.latest.number
        || descriptor.entries.len() != entries.len()
    {
        return Err(invalid_data(
            "The prepared backup descriptor does not match the frozen project snapshot.",
        ));
    }
    let mut recorded: BTreeMap<&str, &BackupEntry> = BTreeMap::new();
    for entry in &descriptor.entries {
        if recorded.insert(entry.path.as_str(), entry).is_some() {
            return Err(invalid_data(
                "The prepared backup descriptor lists a path more than once.",
            ));
        }
    }
    for entry in entries {
        let Some(recorded) = recorded.get(entry.path.as_str()) else {
            return Err(invalid_data(
                "The prepared backup descriptor omits a staged path.",
            ));
        };
        if recorded.kind != entry.kind || recorded.mode != entry.mode {
            return Err(invalid_data(
                "The prepared backup descriptor disagrees with the staged snapshot.",
            ));
        }
        match entry.kind {
            BackupKind::Directory => {
                if recorded.sha256.is_some() || recorded.size.is_some() {
                    return Err(invalid_data(
                        "The prepared backup descriptor records content for a folder.",
                    ));
                }
            }
            BackupKind::File => {
                if recorded.size != Some(entry.size) {
                    return Err(invalid_data(
                        "The prepared backup descriptor records a wrong file size.",
                    ));
                }
                if let Some(expected) = &entry.expected
                    && recorded.sha256.as_deref() != Some(expected.as_str())
                {
                    return Err(invalid_data(
                        "The prepared backup descriptor records a wrong object hash.",
                    ));
                }
            }
        }
    }
    Ok(())
}

struct RestoreEntry {
    kind: BackupKind,
    mode: u32,
    sha256: Option<String>,
    size: Option<u64>,
    index: Option<usize>,
}

struct RestorePlan {
    project_id: String,
    latest_revision: i64,
    entries: BTreeMap<String, RestoreEntry>,
    directories: Vec<String>,
    files: Vec<String>,
}

impl RestorePlan {
    fn object_hashes(&self) -> BTreeSet<String> {
        self.entries
            .keys()
            .filter_map(|path| path.strip_prefix(".openlatex/objects/"))
            .map(str::to_owned)
            .collect()
    }
}

fn read_descriptor(
    archive: &mut ZipArchive<File>,
    cancel: &AtomicBool,
) -> io::Result<BackupDescriptor> {
    require_active(cancel, "backup restore")?;
    let mut entry = match archive.by_name(DESCRIPTOR_NAME) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => {
            return Err(invalid_data(
                "The archive is not a complete OpenLaTeX backup: it has no .openlatex-backup.json descriptor.",
            ));
        }
        Err(error) => return Err(zip_error(error)),
    };
    if entry.encrypted() {
        return Err(invalid_data("Encrypted backup archives are not supported."));
    }
    if entry.is_symlink() || entry.is_dir() {
        return Err(invalid_data("The backup descriptor is not a regular file."));
    }
    let size = entry.size();
    if size > MAX_DESCRIPTOR_BYTES {
        return Err(invalid_data("The backup descriptor is unreasonably large."));
    }
    if entry.compressed_size() == 0 && size > 0 {
        return Err(invalid_data(
            "The backup descriptor has an invalid compressed size.",
        ));
    }
    if size > 0 && size / entry.compressed_size().max(1) > MAX_COMPRESSION_RATIO {
        return Err(invalid_data(
            "The backup descriptor exceeds the supported compression ratio.",
        ));
    }
    let mut bytes = Vec::new();
    (&mut entry)
        .take(MAX_DESCRIPTOR_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 != size {
        return Err(invalid_data(
            "The backup descriptor changed while it was read.",
        ));
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| invalid_data(format!("The backup descriptor is damaged: {error}")))
}

fn plan_restore(
    descriptor: BackupDescriptor,
    archive: &mut ZipArchive<File>,
) -> io::Result<RestorePlan> {
    if descriptor.format_version != DESCRIPTOR_VERSION {
        return Err(invalid_data(
            "This backup archive uses an unsupported format version; update the application before restoring it.",
        ));
    }
    if !is_hex(&descriptor.project_id, 32) {
        return Err(invalid_data(
            "The backup descriptor records an invalid project identity.",
        ));
    }
    if descriptor.latest_revision < 1 {
        return Err(invalid_data(
            "The backup descriptor records no latest revision.",
        ));
    }
    if descriptor.entries.len() as u64 > MAX_ENTRIES {
        return Err(invalid_data(
            "The backup archive contains more entries than a restore supports.",
        ));
    }
    let mut entries: BTreeMap<String, RestoreEntry> = BTreeMap::new();
    let mut aliases: BTreeMap<String, String> = BTreeMap::new();
    for entry in descriptor.entries {
        classify_entry(&entry)?;
        if entry.mode > 0o777 {
            return Err(invalid_data(
                "A backup entry records permissions outside the supported POSIX bits.",
            ));
        }
        match entry.kind {
            BackupKind::File => {
                let hash = entry
                    .sha256
                    .as_deref()
                    .ok_or_else(|| invalid_data("A backup file entry has no content hash."))?;
                if !is_hex(hash, 64) {
                    return Err(invalid_data(
                        "A backup file entry records an invalid content hash.",
                    ));
                }
                let size = entry
                    .size
                    .ok_or_else(|| invalid_data("A backup file entry has no size."))?;
                if size > MAX_FILE_BYTES {
                    return Err(invalid_data(
                        "A backup file exceeds the supported single-file size.",
                    ));
                }
            }
            BackupKind::Directory => {
                if entry.sha256.is_some() || entry.size.is_some() {
                    return Err(invalid_data("A backup folder entry records file content."));
                }
            }
        }
        if entries
            .insert(
                entry.path.clone(),
                RestoreEntry {
                    kind: entry.kind,
                    mode: entry.mode,
                    sha256: entry.sha256,
                    size: entry.size,
                    index: None,
                },
            )
            .is_some()
        {
            return Err(invalid_data(format!(
                "The backup descriptor lists {} more than once.",
                entry.path
            )));
        }
        let alias = alias_key(&entry.path);
        if let Some(existing) = aliases.insert(alias, entry.path.clone()) {
            return Err(invalid_data(format!(
                "Two backup entries collide on a case-insensitive or Unicode-normalizing filesystem: {existing} and {}.",
                entry.path
            )));
        }
    }
    for (path, kind) in [
        (".openlatex", BackupKind::Directory),
        (".openlatex/objects", BackupKind::Directory),
        (".openlatex/history.sqlite", BackupKind::File),
        (".openlatex/manifest.json", BackupKind::File),
    ] {
        match entries.get(path) {
            Some(entry) if entry.kind == kind => {}
            _ => {
                return Err(invalid_data(
                    "The backup archive is missing required project history metadata.",
                ));
            }
        }
    }

    let mut total = 0_u64;
    for entry in entries.values() {
        if let Some(size) = entry.size {
            total = total.saturating_add(size);
        }
    }
    if total > MAX_TOTAL_BYTES {
        return Err(invalid_data(
            "The backup archive expands beyond the supported restore size.",
        ));
    }

    if archive.len() as u64 > MAX_ENTRIES + 1 {
        return Err(invalid_data(
            "The backup archive contains more entries than a restore supports.",
        ));
    }
    let mut observed_descriptor = false;
    let mut matched = BTreeSet::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(zip_error)?;
        let name = entry.name().map_err(zip_error)?.into_owned();
        if name == DESCRIPTOR_NAME {
            if observed_descriptor {
                return Err(invalid_data(
                    "The backup archive contains its descriptor more than once.",
                ));
            }
            observed_descriptor = true;
            continue;
        }
        let (path, kind) = split_entry_name(&name)?;
        let Some(planned) = entries.get(path) else {
            return Err(invalid_data(format!(
                "The backup archive contains {path}, which its descriptor does not list."
            )));
        };
        if planned.kind != kind || entry.is_dir() != (kind == BackupKind::Directory) {
            return Err(invalid_data(format!(
                "The backup archive entry {path} has the wrong type."
            )));
        }
        if entry.encrypted() {
            return Err(invalid_data("Encrypted backup archives are not supported."));
        }
        if entry.is_symlink() {
            return Err(invalid_data(
                "The backup archive contains a symbolic link entry.",
            ));
        }
        if let Some(mode) = entry.unix_mode() {
            let file_type = mode & 0o170000;
            let permitted = match kind {
                BackupKind::File => file_type == 0 || file_type == 0o100000,
                BackupKind::Directory => file_type == 0o040000,
            };
            if !permitted {
                return Err(invalid_data(format!(
                    "The backup archive entry {path} is not a regular file or folder."
                )));
            }
        }
        if kind == BackupKind::File {
            let size = entry.size();
            if Some(size) != planned.size {
                return Err(invalid_data(format!(
                    "The backup archive entry {path} does not match its recorded size."
                )));
            }
            if entry.compressed_size() == 0 && size > 0 {
                return Err(invalid_data(format!(
                    "The backup archive entry {path} has an invalid compressed size."
                )));
            }
            if size > 0 && size / entry.compressed_size().max(1) > MAX_COMPRESSION_RATIO {
                return Err(invalid_data(format!(
                    "The backup archive entry {path} exceeds the supported compression ratio."
                )));
            }
        } else if entry.size() != 0 || entry.compressed_size() != 0 {
            return Err(invalid_data(format!(
                "The backup archive folder entry {path} carries file content."
            )));
        }
        if !matched.insert(path.to_owned()) {
            return Err(invalid_data(format!(
                "The backup archive contains {path} more than once."
            )));
        }
        if let Some(planned) = entries.get_mut(path) {
            planned.index = Some(index);
        }
    }
    if !observed_descriptor {
        return Err(invalid_data(
            "The backup archive is missing its descriptor.",
        ));
    }
    if matched.len() != entries.len() {
        return Err(invalid_data(
            "The backup archive omits files or folders that its descriptor lists.",
        ));
    }

    let mut directories: Vec<String> = entries
        .iter()
        .filter(|(_, entry)| entry.kind == BackupKind::Directory)
        .map(|(path, _)| path.clone())
        .collect();
    let tree_directories: BTreeSet<&str> = directories.iter().map(String::as_str).collect();
    let mut files: Vec<String> = entries
        .iter()
        .filter(|(_, entry)| entry.kind == BackupKind::File)
        .map(|(path, _)| path.clone())
        .collect();
    for file in &files {
        for ancestor in Path::new(file).ancestors().skip(1) {
            let Some(ancestor) = ancestor.to_str() else {
                return Err(invalid_data("A backup path is not UTF-8."));
            };
            if ancestor.is_empty() {
                continue;
            }
            if !tree_directories.contains(ancestor) {
                return Err(invalid_data(format!(
                    "The backup archive stores {file} beneath {ancestor}, which it does not record as a folder."
                )));
            }
        }
    }
    drop(tree_directories);
    directories.sort_by_key(|path| (path.split('/').count(), path.clone()));
    files.sort();
    Ok(RestorePlan {
        project_id: descriptor.project_id,
        latest_revision: descriptor.latest_revision,
        entries,
        directories,
        files,
    })
}

fn split_entry_name(name: &str) -> io::Result<(&str, BackupKind)> {
    match name.strip_suffix('/') {
        Some(path) => {
            if path.is_empty() || path.ends_with('/') {
                return Err(invalid_data(
                    "The backup archive contains an invalid folder entry.",
                ));
            }
            Ok((path, BackupKind::Directory))
        }
        None => Ok((name, BackupKind::File)),
    }
}

fn classify_entry(entry: &BackupEntry) -> io::Result<()> {
    classify_path(&entry.path, entry.kind)
}

fn classify_path(path: &str, kind: BackupKind) -> io::Result<()> {
    if path.is_empty() || path.len() > 4096 {
        return Err(invalid_data(
            "The backup descriptor contains an invalid path.",
        ));
    }
    if path.starts_with('/') || path.contains('\\') || path.contains('\0') || path.ends_with('/') {
        return Err(invalid_data(format!(
            "The backup descriptor contains a path that is not relative to the project folder: {path}"
        )));
    }
    let depth = path.split('/').count();
    if depth > MAX_PATH_DEPTH {
        return Err(invalid_data(format!(
            "The backup descriptor path is nested too deeply: {path}"
        )));
    }
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(invalid_data(format!(
                "The backup descriptor path is not a normal relative path: {path}"
            )));
        }
        if component.chars().any(char::is_control) {
            return Err(invalid_data(format!(
                "The backup descriptor path contains control characters: {path}"
            )));
        }
        if component.ends_with(' ') || component.ends_with('.') {
            return Err(invalid_data(format!(
                "The backup descriptor path ends with a space or dot, which some filesystems rewrite: {path}"
            )));
        }
        if is_windows_device_name(component) {
            return Err(invalid_data(format!(
                "The backup descriptor path uses a reserved device name: {path}"
            )));
        }
    }
    if path == DESCRIPTOR_NAME {
        return Err(invalid_data(
            "The backup descriptor path collides with the backup manifest.",
        ));
    }
    let is_directory = kind == BackupKind::Directory;
    if path == ".openlatex" || path == ".openlatex/objects" {
        if !is_directory {
            return Err(invalid_data(
                "The backup archive records project history metadata as a file.",
            ));
        }
        return Ok(());
    }
    if path == ".openlatex/history.sqlite" || path == ".openlatex/manifest.json" {
        if is_directory {
            return Err(invalid_data(
                "The backup archive records a project history file as a folder.",
            ));
        }
        return Ok(());
    }
    if let Some(object) = path.strip_prefix(".openlatex/objects/") {
        if is_directory || !is_hex(object, 64) {
            return Err(invalid_data(
                "The backup archive contains an invalid history object entry.",
            ));
        }
        return Ok(());
    }
    if path.starts_with(".openlatex/") {
        return Err(invalid_data(format!(
            "The backup archive contains unsupported project history metadata: {path}"
        )));
    }
    validate_path(path)
}

fn is_windows_device_name(component: &str) -> bool {
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches(' ');
    if stem.eq_ignore_ascii_case("con")
        || stem.eq_ignore_ascii_case("prn")
        || stem.eq_ignore_ascii_case("aux")
        || stem.eq_ignore_ascii_case("nul")
    {
        return true;
    }
    let bytes = stem.as_bytes();
    if bytes.len() == 4 {
        let prefix = &bytes[..3];
        let digit = bytes[3];
        if (prefix.eq_ignore_ascii_case(b"com") || prefix.eq_ignore_ascii_case(b"lpt"))
            && digit.is_ascii_digit()
            && digit != b'0'
        {
            return true;
        }
    }
    false
}

fn alias_key(path: &str) -> String {
    path.split('/')
        .map(fold_component)
        .collect::<Vec<_>>()
        .join("/")
}

fn fold_component(component: &str) -> String {
    let mut folded = String::with_capacity(component.len());
    for character in component.chars() {
        for lower in character.to_lowercase() {
            if is_combining_mark(lower) {
                continue;
            }
            folded.push(base_letter(lower));
        }
    }
    folded
}

fn is_combining_mark(character: char) -> bool {
    let code = character as u32;
    matches!(
        code,
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F
    )
}

/// Canonical base letter for precomposed Latin letters, so composed and decomposed spellings
/// of the same name compare equal.
fn base_letter(character: char) -> char {
    match character {
        '\u{00e0}'..='\u{00e5}' => 'a',
        '\u{00e7}' => 'c',
        '\u{00e8}'..='\u{00eb}' => 'e',
        '\u{00ec}'..='\u{00ef}' => 'i',
        '\u{00f1}' => 'n',
        '\u{00f2}'..='\u{00f6}' => 'o',
        '\u{00f9}'..='\u{00fc}' => 'u',
        '\u{00fd}' | '\u{00ff}' => 'y',
        '\u{0101}' | '\u{0103}' | '\u{0105}' => 'a',
        '\u{0107}' | '\u{0109}' | '\u{010b}' | '\u{010d}' => 'c',
        '\u{010f}' | '\u{0111}' => 'd',
        '\u{0113}' | '\u{0115}' | '\u{0117}' | '\u{0119}' | '\u{011b}' => 'e',
        '\u{011d}' | '\u{011f}' | '\u{0121}' | '\u{0123}' => 'g',
        '\u{0125}' | '\u{0127}' => 'h',
        '\u{0129}' | '\u{012b}' | '\u{012d}' | '\u{012f}' => 'i',
        '\u{0135}' => 'j',
        '\u{0137}' => 'k',
        '\u{013a}' | '\u{013c}' | '\u{013e}' => 'l',
        '\u{0144}' | '\u{0146}' | '\u{0148}' => 'n',
        '\u{014d}' | '\u{014f}' | '\u{0151}' => 'o',
        '\u{0155}' | '\u{0157}' | '\u{0159}' => 'r',
        '\u{015b}' | '\u{015d}' | '\u{015f}' | '\u{0161}' => 's',
        '\u{0163}' | '\u{0165}' | '\u{0167}' => 't',
        '\u{0169}' | '\u{016b}' | '\u{016d}' | '\u{016f}' | '\u{0171}' | '\u{0173}' => 'u',
        '\u{0175}' => 'w',
        '\u{0177}' => 'y',
        '\u{017a}' | '\u{017c}' | '\u{017e}' => 'z',
        other => other,
    }
}

fn extract_backup(
    staging: &Path,
    archive: &mut ZipArchive<File>,
    plan: &RestorePlan,
    cancel: &AtomicBool,
) -> io::Result<StagedDirectories> {
    let root = File::open(staging)?;
    set_mode(&root, 0o700)?;
    let mut directories = StagedDirectories::default();
    for path in &plan.directories {
        require_active(cancel, "backup restore")?;
        filesystem::create_directory(&root, Path::new(path), 0o700)?;
        let entry = plan
            .entries
            .get(path)
            .ok_or_else(|| invalid_data("A planned backup folder is missing."))?;
        directories
            .entries
            .push((filesystem::open_entry(&root, Path::new(path))?, entry.mode));
    }
    let mut total = 0_u64;
    for path in &plan.files {
        require_active(cancel, "backup restore")?;
        let planned = plan
            .entries
            .get(path)
            .ok_or_else(|| invalid_data("A planned backup file is missing."))?;
        let index = planned
            .index
            .ok_or_else(|| invalid_data("A planned backup file has no archive entry."))?;
        let expected = planned
            .sha256
            .as_deref()
            .ok_or_else(|| invalid_data("A backup file entry has no content hash."))?;
        let mut entry = archive.by_index(index).map_err(zip_error)?;
        let mut output = private_file(&staging.join(path))?;
        let (hash, written) = stream_file(&mut entry, &mut output, cancel)?;
        if Some(written) != planned.size || hash != expected {
            return Err(invalid_data(format!(
                "The backup archive entry {path} does not match its recorded content."
            )));
        }
        set_mode(&output, planned.mode)?;
        output.sync_all()?;
        total = total.saturating_add(written);
        if total > MAX_TOTAL_BYTES {
            return Err(invalid_data(
                "The backup archive expands beyond the supported restore size.",
            ));
        }
    }
    for (directory, mode) in directories.entries.iter().rev() {
        set_mode(directory, *mode)?;
        directory.sync_all()?;
    }
    filesystem::open_entry(&root, Path::new(".openlatex"))?.sync_all()?;
    root.sync_all()?;
    Ok(directories)
}

fn stream_file<R: Read, W: Write>(
    input: &mut R,
    output: &mut W,
    cancel: &AtomicBool,
) -> io::Result<(String, u64)> {
    let mut digest = Sha256::new();
    let mut written = 0_u64;
    let mut buffer = [0_u8; BUFFER_SIZE];
    loop {
        require_active(cancel, "backup restore")?;
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        written += count as u64;
        if written > MAX_FILE_BYTES {
            return Err(invalid_data(
                "A backup file expands beyond the supported single-file size.",
            ));
        }
        digest.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
    }
    Ok((format!("{:x}", digest.finalize()), written))
}

fn verify_staged_metadata(staging: &Path, plan: &RestorePlan) -> io::Result<()> {
    let metadata = staging.join(".openlatex");
    let manifest_path = metadata.join("manifest.json");
    let bytes = fs::read(&manifest_path)?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(invalid_data)?;
    if manifest.format_version != FORMAT_VERSION || manifest.project_id != plan.project_id {
        return Err(invalid_data(
            "Unsupported or damaged project history manifest.",
        ));
    }
    if manifest
        .origin
        .as_ref()
        .is_some_and(|origin| !is_hex(&origin.project_id, 32) || origin.revision <= 0)
    {
        return Err(invalid_data(
            "Unsupported or damaged project history manifest.",
        ));
    }
    let database = Connection::open_with_flags(
        metadata.join("history.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(database_error)?;
    database
        .execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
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
    let pending: i64 = database
        .query_row("SELECT COUNT(*) FROM pending_restore", [], |row| row.get(0))
        .map_err(database_error)?;
    if pending != 0 {
        return Err(invalid_data(
            "The backup archive records an unfinished restore; it cannot be imported as a new project.",
        ));
    }
    let stored: String = database
        .query_row("SELECT id FROM project", [], |row| row.get(0))
        .map_err(database_error)?;
    if stored != plan.project_id {
        return Err(invalid_data(
            "The backup descriptor, manifest, and history database identities differ.",
        ));
    }
    let latest: Option<i64> = database
        .query_row("SELECT MAX(number) FROM revisions", [], |row| row.get(0))
        .map_err(database_error)?;
    if latest != Some(plan.latest_revision) {
        return Err(invalid_data(
            "The backup archive does not match its recorded latest revision.",
        ));
    }
    Ok(())
}

fn verify_staged_history(staging: &Path, plan: &RestorePlan) -> io::Result<String> {
    let history = History::open(staging)?;
    if history.project_id() != plan.project_id {
        return Err(invalid_data(
            "The restored project identity does not match the backup descriptor.",
        ));
    }
    let numbers: Vec<i64> = {
        let mut statement = history
            .database
            .prepare("SELECT number FROM revisions ORDER BY number")
            .map_err(database_error)?;
        statement
            .query_map([], |row| row.get(0))
            .map_err(database_error)?
            .collect::<Result<_, _>>()
            .map_err(database_error)?
    };
    if numbers.last().copied() != Some(plan.latest_revision) {
        return Err(invalid_data(
            "The backup archive does not match its recorded latest revision.",
        ));
    }
    let mut referenced = BTreeSet::new();
    for number in numbers {
        let revision = history.revision(number)?;
        for file in revision.files {
            referenced.insert(file.object);
        }
    }
    if referenced != plan.object_hashes() {
        return Err(invalid_data(
            "The backup object set does not match its retained revisions.",
        ));
    }
    for object in &referenced {
        history.open_verified_object(object)?;
    }
    let latest = history
        .latest_revision()?
        .ok_or_else(|| invalid_data("The backup archive contains no recorded revision."))?;
    history.verify_working_revision(&latest)?;
    let project_id = history.project_id().to_owned();
    Ok(project_id)
}

/// Restores a complete backup into a new project folder, preserving its recorded identity.
///
/// The archive is fully validated and extracted into a private sibling folder, the staged
/// history is reopened and verified object by object, and only then is the folder published
/// with a single exclusive rename. An existing destination and unrelated folders are never
/// touched.
pub fn restore_backup_zip(
    archive: &Path,
    destination: &Path,
    cancel: &AtomicBool,
) -> io::Result<String> {
    require_active(cancel, "backup restore")?;
    let archive = archive.canonicalize()?;
    let kind = fs::symlink_metadata(&archive)?.file_type();
    if kind.is_symlink() || !kind.is_file() {
        return Err(invalid_data(
            "A complete backup restore requires a regular backup archive file.",
        ));
    }
    let destination = restore_destination(&archive, destination)?;
    let parent_path = destination
        .parent()
        .ok_or_else(|| invalid_data("A restored project requires a destination folder."))?;
    let parent = File::open(parent_path)?;
    require_same_directory(&parent, parent_path)?;

    let mut archive_reader = ZipArchive::new(open_archive_file(&archive)?).map_err(zip_error)?;
    let descriptor = read_descriptor(&mut archive_reader, cancel)?;
    let plan = plan_restore(descriptor, &mut archive_reader)?;
    require_active(cancel, "backup restore")?;

    let staging = Builder::new()
        .prefix(RESTORE_STAGING_PREFIX)
        .tempdir_in(parent_path)?;
    let mut directories = extract_backup(staging.path(), &mut archive_reader, &plan, cancel)?;
    drop(archive_reader);
    verify_staged_metadata(staging.path(), &plan)?;
    let project_id = verify_staged_history(staging.path(), &plan)?;

    require_same_directory(&parent, parent_path)?;
    require_active(cancel, "backup restore")?;
    parent.sync_all()?;
    publish_directory(&parent, staging.path(), &destination)?;
    directories.published = true;
    let _ = staging.keep();
    parent.sync_all().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "The restored project was published at {}, but its folder durability could not be confirmed: {error}. Inspect that folder before retrying.",
                destination.display()
            ),
        )
    })?;
    Ok(project_id)
}

fn backup_destination(root: &Path, destination: &Path) -> io::Result<PathBuf> {
    let name = destination
        .file_name()
        .ok_or_else(|| invalid_data("A complete backup requires a destination filename."))?;
    if Path::new(name).components().count() != 1
        || !matches!(
            Path::new(name).components().next(),
            Some(Component::Normal(_))
        )
        || is_reserved_component(name)
    {
        return Err(invalid_data(
            "The complete backup destination name is reserved or invalid.",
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
            "The complete backup destination parent is not a folder.",
        ));
    }
    let destination = parent.join(name);
    if destination.starts_with(root) || root.starts_with(&destination) {
        return Err(invalid_data(
            "A complete backup must be written outside the project tree.",
        ));
    }
    match destination.symlink_metadata() {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "The complete backup destination already exists; choose a new name or move the existing archive.",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(destination),
        Err(error) => Err(error),
    }
}

fn restore_destination(archive: &Path, destination: &Path) -> io::Result<PathBuf> {
    let name = destination
        .file_name()
        .ok_or_else(|| invalid_data("A restored project requires a destination folder name."))?;
    if Path::new(name).components().count() != 1
        || !matches!(
            Path::new(name).components().next(),
            Some(Component::Normal(_))
        )
        || is_reserved_component(name)
    {
        return Err(invalid_data(
            "The restored project destination name is reserved or invalid.",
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
            "The restored project destination parent is not a folder.",
        ));
    }
    let destination = parent.join(name);
    if destination.as_path() == archive || archive.starts_with(&destination) {
        return Err(invalid_data(
            "A restored project must not replace or contain its backup archive.",
        ));
    }
    match destination.symlink_metadata() {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "The restored project destination already exists; choose a new name or move the existing folder.",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(destination),
        Err(error) => Err(error),
    }
}

fn open_archive_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

fn require_active(cancel: &AtomicBool, operation: &str) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("The {operation} was cancelled."),
        ));
    }
    Ok(())
}

fn zip_error(error: zip::result::ZipError) -> io::Error {
    match error {
        zip::result::ZipError::Io(error) => error,
        other => io::Error::new(io::ErrorKind::InvalidData, other),
    }
}
