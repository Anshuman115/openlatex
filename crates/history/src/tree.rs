use super::{
    History, ProjectSettings, Revision, SnapshotDirectory, SnapshotFile, database_error,
    filesystem, invalid_data, is_hex, new_identity, validate_path,
};
use openlatex_document::{NodeKind, project};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

/// Largest byte payload accepted by a single tree change. A change carries bytes, never a
/// filesystem path to read, and this bound keeps one change from exhausting memory or history.
pub const MAX_ASSET_BYTES: u64 = 128 * 1024 * 1024;

/// Largest recorded source scanned per file when reporting reference impact.
pub const MAX_REFERENCE_SCAN_BYTES: u64 = 4 * 1024 * 1024;

const TEXT_EXTENSIONS: &[&str] = &[
    "tex", "ltx", "sty", "cls", "bib", "bst", "bbx", "cbx", "lbx", "def", "cfg", "clo", "fd",
    "lua", "txt", "md", "csv", "json", "yaml", "yml", "toml", "ini", "py", "r", "rnw", "rmd", "sh",
];
const SOURCE_EXTENSIONS: &[&str] = &["tex", "ltx", "sty", "cls"];

/// One user-visible change to the recorded project tree.
///
/// `kind` selects the variant and every field name is camelCase on the wire so the UI can submit
/// a change without translating it. Destructive variants name a recorded identity instead of a
/// path; an external rename is never guessed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum TreeChange {
    CreateFile {
        path: String,
        contents: Vec<u8>,
        mode: u32,
    },
    CreateDirectory {
        path: String,
        mode: u32,
    },
    Rename {
        file_or_directory_id: String,
        destination: String,
    },
    Delete {
        file_or_directory_id: String,
    },
    ReplaceAsset {
        file_id: String,
        contents: Vec<u8>,
    },
    SetSettings {
        settings: ProjectSettings,
    },
}

/// One recorded source location that names a path literally. Nothing is rewritten; the UI decides
/// what to show the author.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceReference {
    pub file_id: String,
    pub path: String,
    pub line: u32,
    pub command: String,
    pub reference: String,
}

/// Result of restoring one recorded file version. `path` is where the file was materialized,
/// which may be its current path instead of the path recorded in the chosen revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoredFile {
    pub revision: i64,
    pub file_id: String,
    pub path: String,
}

struct DesiredTree {
    files: BTreeMap<String, SnapshotFile>,
    directories: BTreeMap<String, SnapshotDirectory>,
    settings: ProjectSettings,
}

impl DesiredTree {
    fn from_revision(revision: &Revision) -> Self {
        Self {
            files: revision
                .files
                .iter()
                .cloned()
                .map(|file| (file.path.clone(), file))
                .collect(),
            directories: revision
                .directories
                .iter()
                .cloned()
                .map(|directory| (directory.path.clone(), directory))
                .collect(),
            settings: revision.settings.clone(),
        }
    }

    fn matches(&self, revision: &Revision) -> bool {
        self.settings == revision.settings
            && self.files.len() == revision.files.len()
            && self.directories.len() == revision.directories.len()
            && revision
                .files
                .iter()
                .all(|file| self.files.get(&file.path) == Some(file))
            && revision
                .directories
                .iter()
                .all(|directory| self.directories.get(&directory.path) == Some(directory))
    }
}

impl History {
    /// Applies one tree change on top of `expected_revision` and returns the new revision.
    ///
    /// Objects become durable first, the new revision and its pending intent commit together, and
    /// only then does the working tree change through the same staged recovery used by
    /// [`History::restore`]. A change that leaves the tree identical records no revision and
    /// returns `expected_revision`.
    pub fn apply_tree_change(
        &mut self,
        expected_revision: i64,
        change: TreeChange,
        actor: &str,
    ) -> io::Result<i64> {
        self.require_same_root()?;
        self.recover_pending()?;
        if actor.is_empty() {
            return Err(invalid_data(
                "A named actor is required to change the project tree.",
            ));
        }
        let latest = self.latest_revision()?.ok_or_else(stale_tree)?;
        if latest.number != expected_revision {
            return Err(stale_tree());
        }
        self.verify_working_revision(&latest)?;
        let mut desired = DesiredTree::from_revision(&latest);
        let previous_root = latest
            .files
            .iter()
            .find(|file| file.path == latest.settings.root_file)
            .map(|file| file.id.clone());
        let (event_type, label, settings_replaced) = match change {
            TreeChange::CreateFile {
                path,
                contents,
                mode,
            } => {
                self.create_file(&mut desired, &path, &contents, mode)?;
                ("create_file", format!("Create {path}"), false)
            }
            TreeChange::CreateDirectory { path, mode } => {
                self.create_directory(&mut desired, &path, mode)?;
                ("create_directory", format!("Create {path}"), false)
            }
            TreeChange::Rename {
                file_or_directory_id,
                destination,
            } => {
                let source =
                    self.rename_entry(&mut desired, &file_or_directory_id, &destination)?;
                ("rename", format!("Rename {source} to {destination}"), false)
            }
            TreeChange::Delete {
                file_or_directory_id,
            } => {
                let path = Self::delete_entry(&mut desired, &file_or_directory_id)?;
                ("delete", format!("Delete {path}"), false)
            }
            TreeChange::ReplaceAsset { file_id, contents } => {
                let path = self.replace_asset(&mut desired, &file_id, &contents)?;
                ("asset", format!("Replace {path}"), false)
            }
            TreeChange::SetSettings { settings } => {
                Self::set_settings(&mut desired, settings)?;
                ("settings", "Change project settings".to_owned(), true)
            }
        };
        let root_consistent = settings_replaced
            || previous_root.as_ref().is_none_or(|root| {
                desired
                    .files
                    .get(&desired.settings.root_file)
                    .map(|file| &file.id)
                    == Some(root)
            });
        if !root_consistent {
            return Err(root_conflict());
        }
        if desired.matches(&latest) {
            return Ok(latest.number);
        }
        self.verify_desired_objects(&desired)?;
        self.commit_tree_change(latest.number, &desired, actor, event_type, &label)
    }

    /// Restores one recorded file version as a new revision without touching the rest of the tree.
    ///
    /// The current path wins when the identity still exists, so a renamed file keeps its new path;
    /// a deleted file returns to its recorded path with the recorded parent folders. A different
    /// file that now occupies that path is preserved and the restore fails.
    pub fn restore_file(
        &mut self,
        target_revision: i64,
        file_id: &str,
        actor: &str,
    ) -> io::Result<RestoredFile> {
        self.require_same_root()?;
        self.recover_pending()?;
        if actor.is_empty() {
            return Err(invalid_data("A named actor is required to restore a file."));
        }
        if !is_hex(file_id, 32) {
            return Err(invalid_data("Invalid recorded file identity."));
        }
        let latest = self.latest_revision()?.ok_or_else(stale_tree)?;
        if target_revision <= 0 || target_revision > latest.number {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "The chosen revision is not recorded in this project.",
            ));
        }
        let target = self.revision(target_revision)?;
        let historical = target
            .files
            .iter()
            .find(|file| file.id == file_id)
            .cloned()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "The chosen revision does not record that file.",
                )
            })?;
        self.verify_working_revision(&latest)?;
        let path = match latest.files.iter().find(|file| file.id == file_id) {
            Some(current) => current.path.clone(),
            None => historical.path.clone(),
        };
        if latest
            .directories
            .iter()
            .any(|directory| directory.path == path)
        {
            return Err(occupied(&path));
        }
        if latest
            .files
            .iter()
            .any(|file| file.path == path && file.id != file_id)
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{path} now records another file; it is preserved. Rename or delete it, then restore again."
                ),
            ));
        }
        let mut desired = DesiredTree::from_revision(&latest);
        self.require_ancestors(&mut desired, &target, &path)?;
        desired.files.insert(
            path.clone(),
            SnapshotFile {
                id: historical.id.clone(),
                path: path.clone(),
                object: historical.object.clone(),
                mode: historical.mode,
            },
        );
        if desired.matches(&latest) {
            return Ok(RestoredFile {
                revision: latest.number,
                file_id: file_id.to_owned(),
                path,
            });
        }
        self.verify_desired_objects(&desired)?;
        let revision = self.commit_tree_change(
            latest.number,
            &desired,
            actor,
            "restore_file",
            &format!("Restore {path}"),
        )?;
        Ok(RestoredFile {
            revision,
            file_id: file_id.to_owned(),
            path,
        })
    }

    /// Reports where the latest recorded sources name `target_path` literally.
    ///
    /// Only `\input`, `\include`, and `\includegraphics` arguments are resolved, relative to the
    /// naming file, and `\input`/`\include` also match the target with its `.tex` suffix added.
    /// Commented-out and non-literal arguments are ignored, and no source is rewritten.
    pub fn reference_impact(&self, target_path: &str) -> io::Result<Vec<SourceReference>> {
        validate_path(target_path)?;
        let Some(latest) = self.latest_revision()? else {
            return Ok(Vec::new());
        };
        let mut impact = Vec::new();
        for file in &latest.files {
            if !has_extension(&file.path, SOURCE_EXTENSIONS) {
                continue;
            }
            let Some(source) = self.read_source(&file.object)? else {
                continue;
            };
            for node in project(&source, 0)
                .nodes
                .iter()
                .filter(|node| node.kind == NodeKind::Include)
            {
                let Some(reference) = node.text.as_deref() else {
                    continue;
                };
                if node.source.start >= source.len()
                    || source.as_bytes()[node.source.start] != b'\\'
                {
                    continue;
                }
                let command = command_name(&source, node.source.start);
                let Some(candidate) = resolve_reference(&file.path, reference.trim()) else {
                    continue;
                };
                let names_target = candidate == target_path
                    || (matches!(command, "input" | "include")
                        && target_path.strip_suffix(".tex") == Some(candidate.as_str()));
                if !names_target {
                    continue;
                }
                let line = source[..node.source.start].matches('\n').count();
                impact.push(SourceReference {
                    file_id: file.id.clone(),
                    path: file.path.clone(),
                    line: u32::try_from(line + 1).unwrap_or(u32::MAX),
                    command: command.to_owned(),
                    reference: reference.trim().to_owned(),
                });
            }
        }
        Ok(impact)
    }

    fn create_file(
        &self,
        desired: &mut DesiredTree,
        path: &str,
        contents: &[u8],
        mode: u32,
    ) -> io::Result<()> {
        validate_path(path)?;
        require_file_mode(mode)?;
        require_content(path, contents)?;
        if desired.files.contains_key(path) || desired.directories.contains_key(path) {
            return Err(occupied(path));
        }
        Self::require_parent_directory(desired, path)?;
        require_casefold_available(desired, path)?;
        self.require_unclaimed(path, None)?;
        let object = self.publish_object(contents)?;
        desired.files.insert(
            path.to_owned(),
            SnapshotFile {
                id: new_identity()?,
                path: path.to_owned(),
                object,
                mode,
            },
        );
        Ok(())
    }

    fn create_directory(&self, desired: &mut DesiredTree, path: &str, mode: u32) -> io::Result<()> {
        validate_path(path)?;
        require_directory_mode(mode)?;
        if desired.files.contains_key(path) || desired.directories.contains_key(path) {
            return Err(occupied(path));
        }
        Self::require_parent_directory(desired, path)?;
        require_casefold_available(desired, path)?;
        self.require_unclaimed(path, None)?;
        desired.directories.insert(
            path.to_owned(),
            SnapshotDirectory {
                id: new_identity()?,
                path: path.to_owned(),
                mode,
            },
        );
        Ok(())
    }

    fn rename_entry(
        &self,
        desired: &mut DesiredTree,
        id: &str,
        destination: &str,
    ) -> io::Result<String> {
        validate_path(destination)?;
        if !is_hex(id, 32) {
            return Err(invalid_data("Invalid recorded file or folder identity."));
        }
        let file_source = desired
            .files
            .values()
            .find(|file| file.id == id)
            .map(|file| file.path.clone());
        let directory_source = desired
            .directories
            .values()
            .find(|directory| directory.id == id)
            .map(|directory| directory.path.clone());
        let source = match (file_source, directory_source) {
            (Some(path), None) | (None, Some(path)) => path,
            (None, None) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "The latest revision does not record that file or folder.",
                ));
            }
            (Some(_), Some(_)) => {
                return Err(invalid_data(
                    "A recorded identity cannot name both a file and a folder.",
                ));
            }
        };
        if source == destination {
            return Err(invalid_data("A rename requires a different destination."));
        }
        let is_directory = desired.directories.contains_key(&source);
        let prefix = format!("{source}/");
        if is_directory && destination.starts_with(prefix.as_str()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A folder cannot be moved inside itself.",
            ));
        }
        if desired.files.contains_key(destination) || desired.directories.contains_key(destination)
        {
            return Err(occupied(destination));
        }
        Self::require_parent_directory(desired, destination)?;
        self.require_unclaimed(destination, Some(&source))?;
        let moved_root = if desired.settings.root_file == source {
            Some(destination.to_owned())
        } else if desired.settings.root_file.starts_with(prefix.as_str()) {
            Some(moved_path(
                &source,
                destination,
                &desired.settings.root_file,
            ))
        } else {
            None
        };
        let files = std::mem::take(&mut desired.files);
        desired.files = files
            .into_iter()
            .map(|(path, mut file)| {
                let moved = if is_directory {
                    path.starts_with(prefix.as_str())
                } else {
                    path == source
                };
                if moved {
                    file.path = moved_path(&source, destination, &path);
                }
                (file.path.clone(), file)
            })
            .collect();
        let directories = std::mem::take(&mut desired.directories);
        desired.directories = directories
            .into_iter()
            .map(|(path, mut directory)| {
                if path == source || (is_directory && path.starts_with(prefix.as_str())) {
                    directory.path = moved_path(&source, destination, &path);
                }
                (directory.path.clone(), directory)
            })
            .collect();
        if let Some(root) = moved_root {
            desired.settings.root_file = root;
        }
        let folded = casefold(destination);
        let collision = desired
            .files
            .keys()
            .chain(desired.directories.keys())
            .any(|other| other.as_str() != destination && casefold(other) == folded);
        if collision {
            return Err(occupied(destination));
        }
        Ok(source)
    }

    fn delete_entry(desired: &mut DesiredTree, id: &str) -> io::Result<String> {
        if !is_hex(id, 32) {
            return Err(invalid_data("Invalid recorded file or folder identity."));
        }
        let file = desired
            .files
            .values()
            .find(|file| file.id == id)
            .map(|file| file.path.clone());
        let directory = desired
            .directories
            .values()
            .find(|directory| directory.id == id)
            .map(|directory| directory.path.clone());
        let (path, is_directory) = match (file, directory) {
            (Some(path), None) => (path, false),
            (None, Some(path)) => (path, true),
            (None, None) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "The latest revision does not record that file or folder.",
                ));
            }
            (Some(_), Some(_)) => {
                return Err(invalid_data(
                    "A recorded identity cannot name both a file and a folder.",
                ));
            }
        };
        let prefix = format!("{path}/");
        if path == desired.settings.root_file {
            return Err(root_delete_error(&path));
        }
        if is_directory && desired.settings.root_file.starts_with(prefix.as_str()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{path} contains the project root file {}, so it cannot be deleted. Choose another root file, then delete it.",
                    desired.settings.root_file
                ),
            ));
        }
        if is_directory {
            desired
                .files
                .retain(|entry, _| !entry.starts_with(prefix.as_str()));
            desired
                .directories
                .retain(|entry, _| entry != &path && !entry.starts_with(prefix.as_str()));
        } else if desired.files.remove(&path).is_none() {
            return Err(invalid_data(
                "The recorded file disappeared while it was being deleted.",
            ));
        }
        Ok(path)
    }

    fn replace_asset(
        &self,
        desired: &mut DesiredTree,
        id: &str,
        contents: &[u8],
    ) -> io::Result<String> {
        if !is_hex(id, 32) {
            return Err(invalid_data("Invalid recorded file identity."));
        }
        let Some(mut file) = desired.files.values().find(|file| file.id == id).cloned() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "The latest revision does not record that file.",
            ));
        };
        require_content(&file.path, contents)?;
        file.object = self.publish_object(contents)?;
        let path = file.path.clone();
        desired.files.insert(path.clone(), file);
        Ok(path)
    }

    fn set_settings(desired: &mut DesiredTree, settings: ProjectSettings) -> io::Result<()> {
        validate_path(&settings.root_file)?;
        if !matches!(
            settings.engine.as_str(),
            "pdflatex" | "xelatex" | "lualatex"
        ) || settings.runtime.is_empty()
        {
            return Err(invalid_data("A supported engine and runtime are required."));
        }
        if !desired.files.contains_key(&settings.root_file) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "The root file {} is not part of the recorded project tree; create it first.",
                    settings.root_file
                ),
            ));
        }
        desired.settings = settings;
        Ok(())
    }

    fn require_ancestors(
        &self,
        desired: &mut DesiredTree,
        target: &Revision,
        path: &str,
    ) -> io::Result<()> {
        for ancestor in ancestors(path)? {
            if desired.files.contains_key(&ancestor) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "A file now occupies {ancestor}; it is preserved. Move or delete it, then restore again."
                    ),
                ));
            }
            if desired.directories.contains_key(&ancestor) {
                continue;
            }
            let recorded = target
                .directories
                .iter()
                .find(|directory| directory.path == ancestor)
                .cloned()
                .ok_or_else(|| {
                    invalid_data(format!(
                        "The chosen revision does not record the folder {ancestor}."
                    ))
                })?;
            if desired
                .directories
                .values()
                .any(|directory| directory.id == recorded.id)
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "The recorded folder identity for {ancestor} is now at another path; resolve that move before restoring."
                    ),
                ));
            }
            self.require_unclaimed(&ancestor, None)?;
            desired.directories.insert(ancestor, recorded);
        }
        Ok(())
    }

    /// Rejects a destination whose name already resolves to a different entry on this volume.
    /// The filesystem itself decides case and Unicode-normalization equivalence, so no name table
    /// is guessed; an alias of the entry being renamed is allowed.
    fn require_unclaimed(&self, path: &str, allow_same: Option<&str>) -> io::Result<()> {
        let entry = match filesystem::open_entry(&self.root_directory, Path::new(path)) {
            Ok(entry) => entry,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let alias_of_source = allow_same
            .and_then(|source| filesystem::open_entry(&self.root_directory, Path::new(source)).ok())
            .map(|source| same_entry(&entry, &source))
            .transpose()?;
        if alias_of_source == Some(true) {
            return Ok(());
        }
        Err(alias_conflict(path))
    }

    fn require_parent_directory(desired: &DesiredTree, path: &str) -> io::Result<()> {
        let Some(parent) = parent_path(path) else {
            return Ok(());
        };
        if desired.directories.contains_key(parent) {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "The folder {parent} is not part of the recorded project tree; create it first."
            ),
        ))
    }

    fn publish_object(&self, contents: &[u8]) -> io::Result<String> {
        let hash = content_hash(contents);
        let objects = self.metadata.join("objects");
        let object = objects.join(&hash);
        match object.symlink_metadata() {
            Ok(_) => {
                self.open_verified_object(&hash)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut temporary = tempfile::NamedTempFile::new_in(&objects)?;
                temporary.write_all(contents)?;
                temporary.as_file().sync_all()?;
                #[cfg(test)]
                super::fault_tests::boundary("tree.object-synced")?;
                match temporary.persist_noclobber(&object) {
                    Ok(_) => File::open(&objects)?.sync_all()?,
                    Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                        self.open_verified_object(&hash)?;
                    }
                    Err(error) => return Err(error.error),
                }
            }
            Err(error) => return Err(error),
        }
        Ok(hash)
    }

    /// Verifies every distinct recorded object the new revision will reference before the intent
    /// commits, so a damaged object fails the change without leaving a pending materialization.
    fn verify_desired_objects(&self, desired: &DesiredTree) -> io::Result<()> {
        let mut verified = BTreeSet::new();
        for file in desired.files.values() {
            if !verified.insert(file.object.as_str()) {
                continue;
            }
            self.open_verified_object(&file.object)?;
        }
        Ok(())
    }

    fn commit_tree_change(
        &mut self,
        baseline: i64,
        desired: &DesiredTree,
        actor: &str,
        event_type: &str,
        label: &str,
    ) -> io::Result<i64> {
        let created_millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis();
        let created_millis = i64::try_from(created_millis).map_err(invalid_data)?;
        let settings = serde_json::to_string(&desired.settings).map_err(invalid_data)?;
        let token = new_identity()?;
        self.require_same_root()?;
        let transaction = self.database.transaction().map_err(database_error)?;
        transaction
            .execute(
                "INSERT INTO revisions (actor,label,created_millis,settings,event_type) VALUES (?1,?2,?3,?4,?5)",
                params![actor, label, created_millis, settings, event_type],
            )
            .map_err(database_error)?;
        let number = transaction.last_insert_rowid();
        {
            let mut insert = transaction
                .prepare("INSERT INTO files (revision,id,path,object,mode) VALUES (?1,?2,?3,?4,?5)")
                .map_err(database_error)?;
            for file in desired.files.values() {
                insert
                    .execute(params![number, file.id, file.path, file.object, file.mode])
                    .map_err(database_error)?;
            }
            let mut insert = transaction
                .prepare("INSERT INTO directories (revision,id,path,mode) VALUES (?1,?2,?3,?4)")
                .map_err(database_error)?;
            for directory in desired.directories.values() {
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
        transaction
            .execute(
                "INSERT INTO pending_restore (singleton,revision,baseline,token) VALUES (1,?1,?2,?3)",
                params![number, baseline, token],
            )
            .map_err(database_error)?;
        #[cfg(test)]
        super::fault_tests::boundary("tree.before-intent-commit")?;
        transaction.commit().map_err(database_error)?;
        #[cfg(test)]
        super::fault_tests::boundary("tree.intent-committed")?;
        self.recover_pending()?;
        Ok(number)
    }

    fn read_source(&self, hash: &str) -> io::Result<Option<String>> {
        let mut file = self.open_verified_object(hash)?;
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_REFERENCE_SCAN_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_REFERENCE_SCAN_BYTES {
            return Ok(None);
        }
        Ok(String::from_utf8(bytes).ok())
    }
}

fn content_hash(contents: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(contents);
    format!("{:x}", digest.finalize())
}

fn require_content(path: &str, contents: &[u8]) -> io::Result<()> {
    if contents.len() as u64 > MAX_ASSET_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("A single tree change is limited to {MAX_ASSET_BYTES} bytes."),
        ));
    }
    if is_text_path(path) && std::str::from_utf8(contents).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{path} is a text source, so its contents must be valid UTF-8."),
        ));
    }
    Ok(())
}

fn require_file_mode(mode: u32) -> io::Result<()> {
    if mode & !0o777 != 0 || mode & 0o400 == 0 {
        return Err(invalid_data(
            "File modes must be POSIX permission bits that let the project read the file.",
        ));
    }
    Ok(())
}

fn require_directory_mode(mode: u32) -> io::Result<()> {
    if mode & !0o777 != 0 || mode & 0o500 != 0o500 {
        return Err(invalid_data(
            "Folder modes must be POSIX permission bits that let the project list and enter the folder.",
        ));
    }
    Ok(())
}

fn is_text_path(path: &str) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if matches!(name, "latexmkrc" | "Makefile" | "makefile") {
        return true;
    }
    has_extension(path, TEXT_EXTENSIONS)
}

fn has_extension(path: &str, known: &[&str]) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            known
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
}

fn parent_path(path: &str) -> Option<&str> {
    Path::new(path)
        .parent()
        .and_then(Path::to_str)
        .filter(|parent| !parent.is_empty())
}

fn moved_path(source: &str, destination: &str, path: &str) -> String {
    let suffix = &path[source.len()..];
    format!("{destination}{suffix}")
}

fn ancestors(path: &str) -> io::Result<Vec<String>> {
    let mut result = Vec::new();
    let mut current = Path::new(path).parent();
    while let Some(parent) = current {
        if parent.as_os_str().is_empty() {
            break;
        }
        result.push(
            parent
                .to_str()
                .ok_or_else(|| invalid_data("History paths must be UTF-8."))?
                .to_owned(),
        );
        current = parent.parent();
    }
    result.reverse();
    Ok(result)
}

fn casefold(path: &str) -> String {
    path.chars().flat_map(char::to_lowercase).collect()
}

fn require_casefold_available(desired: &DesiredTree, path: &str) -> io::Result<()> {
    let folded = casefold(path);
    if desired
        .files
        .keys()
        .chain(desired.directories.keys())
        .any(|other| casefold(other) == folded)
    {
        return Err(occupied(path));
    }
    Ok(())
}

fn command_name(source: &str, start: usize) -> &str {
    let rest = &source[start..];
    let body = rest.strip_prefix('\\').unwrap_or(rest);
    let end = body
        .find(|character: char| !character.is_ascii_alphabetic())
        .unwrap_or(body.len());
    &body[..end]
}

fn resolve_reference(referrer: &str, argument: &str) -> Option<String> {
    if argument.is_empty()
        || argument.starts_with('/')
        || argument
            .chars()
            .any(|character| matches!(character, '\\' | '{' | '}' | '%' | '#' | '\n'))
    {
        return None;
    }
    let mut components: Vec<&str> = Vec::new();
    if let Some(parent) = parent_path(referrer) {
        components.extend(parent.split('/').filter(|part| !part.is_empty()));
    }
    for part in argument.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                components.pop()?;
            }
            other => components.push(other),
        }
    }
    if components.is_empty() {
        return None;
    }
    Some(components.join("/"))
}

#[cfg(unix)]
fn same_entry(left: &File, right: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let left = left.metadata()?;
    let right = right.metadata()?;
    Ok(left.dev() == right.dev() && left.ino() == right.ino())
}

#[cfg(not(unix))]
fn same_entry(_left: &File, _right: &File) -> io::Result<bool> {
    Ok(false)
}

fn occupied(path: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{path} is already part of the recorded project tree; it is preserved."),
    )
}

fn alias_conflict(path: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "{path} collides with an existing entry whose name differs only by case or Unicode normalization; it is preserved."
        ),
    )
}

fn stale_tree() -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        "The change base is no longer the latest history revision; newer durable work is preserved.",
    )
}

fn root_delete_error(path: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{path} is the project root file, so it cannot be deleted. Choose another root file, then delete it."
        ),
    )
}

fn root_conflict() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "The change would leave the project root file inconsistent with the recorded tree. Choose a replacement root file explicitly.",
    )
}

#[cfg(test)]
mod tree_fault_tests {
    use super::{History, ProjectSettings, TreeChange};
    use std::{fs, io, path::Path, process::Command};
    use tempfile::tempdir;

    const BOUNDARIES: &[&str] = &["tree.object-synced", "tree.before-intent-commit"];

    fn prepare(root: &Path) {
        fs::create_dir(root.join("chapters")).unwrap();
        fs::write(root.join("main.tex"), b"Root").unwrap();
        let mut history = History::create(root).unwrap();
        let base = history
            .capture(
                &ProjectSettings {
                    root_file: "main.tex".into(),
                    engine: "pdflatex".into(),
                    runtime: "tree-fault-fixture".into(),
                },
                "Ada",
                None,
            )
            .unwrap();
        assert_eq!(base, 1);
    }

    fn child(root: &Path, boundary: &str, mode: &str) -> std::process::ExitStatus {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "tree::tree_fault_tests::tree_child",
                "--nocapture",
            ])
            .env("OPENLATEX_FAULT_PROJECT", root)
            .env("OPENLATEX_FAULT_BOUNDARY", boundary)
            .env("OPENLATEX_FAULT_MODE", mode)
            .output()
            .map(|output| {
                if output.status.code() != Some(78) && output.status.success() {
                    eprintln!("child stdout: {}", String::from_utf8_lossy(&output.stdout));
                }
                output.status
            })
            .unwrap()
    }

    #[test]
    #[ignore]
    fn tree_child() {
        let root =
            std::env::var_os("OPENLATEX_FAULT_PROJECT").expect("requires isolated parent test");
        let mut history = History::open(Path::new(&root)).unwrap();
        let base = history.latest_revision().unwrap().unwrap().number;
        let change = TreeChange::CreateFile {
            path: "chapters/added.tex".into(),
            contents: b"Added by fault child".to_vec(),
            mode: 0o644,
        };
        if let Err(error) = history.apply_tree_change(base, change, "Fault actor") {
            match error.kind() {
                io::ErrorKind::StorageFull => std::process::exit(78),
                io::ErrorKind::AlreadyExists => std::process::exit(79),
                _ => panic!("Unexpected tree change failure: {error}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_killed_tree_change_reopens_with_its_recorded_intent_materialized() {
        use std::os::unix::process::ExitStatusExt;
        let project = tempdir().unwrap();
        prepare(project.path());
        let status = child(project.path(), "tree.intent-committed", "kill");
        assert_eq!(
            status.signal(),
            Some(libc::SIGKILL),
            "boundary was not exercised: {status}"
        );
        let history = History::open(project.path()).unwrap();
        assert_eq!(
            fs::read(project.path().join("chapters/added.tex")).unwrap(),
            b"Added by fault child"
        );
        let latest = history.latest_revision().unwrap().unwrap();
        assert_eq!(latest.number, 2);
        assert_eq!(latest.event_type, "create_file");
        for file in &latest.files {
            history.open_verified_object(&file.object).unwrap();
        }
    }

    #[test]
    fn storage_full_before_the_intent_commit_leaves_no_revision_or_working_change() {
        for boundary in BOUNDARIES {
            let project = tempdir().unwrap();
            prepare(project.path());
            let status = child(project.path(), boundary, "full");
            assert_eq!(
                status.code(),
                Some(78),
                "boundary did not return storage-full: {boundary}, status {status}"
            );
            let history = History::open(project.path()).unwrap();
            assert_eq!(
                history.latest_revision().unwrap().unwrap().number,
                1,
                "boundary recorded a revision: {boundary}"
            );
            assert!(!project.path().join("chapters/added.tex").exists());
            assert_eq!(fs::read(project.path().join("main.tex")).unwrap(), b"Root");
        }
    }
}
