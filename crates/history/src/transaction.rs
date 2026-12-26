use super::{
    History, SnapshotDirectory, SnapshotFile, database_error, filesystem, invalid_data,
    new_identity,
};
use rusqlite::{OptionalExtension, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Seek},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(PartialEq, Eq)]
enum EntryState {
    Missing,
    File { hash: String, mode: u32 },
    Directory { mode: u32 },
}

#[derive(Clone, Copy)]
enum SnapshotEntry<'a> {
    File(&'a SnapshotFile),
    Directory(&'a SnapshotDirectory),
}

impl SnapshotEntry<'_> {
    fn matches(self, actual: &EntryState) -> bool {
        match (self, actual) {
            (Self::File(file), EntryState::File { hash, mode }) => {
                file.object == *hash && file.mode == *mode
            }
            (Self::Directory(directory), EntryState::Directory { mode }) => directory.mode == *mode,
            _ => false,
        }
    }
}

fn matches_entry(expected: Option<SnapshotEntry<'_>>, actual: &EntryState) -> bool {
    expected.map_or(*actual == EntryState::Missing, |entry| {
        entry.matches(actual)
    })
}

fn entries(revision: &super::Revision) -> BTreeMap<&str, SnapshotEntry<'_>> {
    let mut result = BTreeMap::new();
    for file in &revision.files {
        result.insert(file.path.as_str(), SnapshotEntry::File(file));
    }
    for directory in &revision.directories {
        result.insert(directory.path.as_str(), SnapshotEntry::Directory(directory));
    }
    result
}

impl History {
    pub fn restore(&mut self, target: i64, actor: &str) -> io::Result<i64> {
        self.require_same_root()?;
        self.recover_pending()?;
        let target = self.revision(target)?;
        for file in &target.files {
            self.open_verified_object(&file.object)?;
        }
        let latest: i64 = self
            .database
            .query_row("SELECT MAX(number) FROM revisions", [], |row| row.get(0))
            .map_err(database_error)?;
        let current_settings = self.revision(latest)?.settings;
        let baseline = self.capture(&current_settings, actor, Some("Before restore"))?;
        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis();
        let created = i64::try_from(created).map_err(invalid_data)?;
        let settings = serde_json::to_string(&target.settings).map_err(invalid_data)?;
        let token = new_identity()?;
        let transaction = self.database.transaction().map_err(database_error)?;
        transaction.execute("INSERT INTO revisions (actor,label,created_millis,settings,event_type) VALUES (?1,'Restore',?2,?3,'restore')",params![actor,created,settings]).map_err(database_error)?;
        let restored = transaction.last_insert_rowid();
        transaction.execute("INSERT INTO files (revision,id,path,object,mode) SELECT ?1,id,path,object,mode FROM files WHERE revision=?2",params![restored,target.number]).map_err(database_error)?;
        transaction.execute("INSERT INTO directories (revision,id,path,mode) SELECT ?1,id,path,mode FROM directories WHERE revision=?2",params![restored,target.number]).map_err(database_error)?;
        transaction.execute("INSERT INTO pending_restore (singleton,revision,baseline,token) VALUES (1,?1,?2,?3)",params![restored,baseline,token]).map_err(database_error)?;
        #[cfg(test)]
        super::fault_tests::boundary("restore.before-intent-commit")?;
        transaction.commit().map_err(database_error)?;
        #[cfg(test)]
        super::fault_tests::boundary("restore.intent-committed")?;
        self.recover_pending()?;
        Ok(restored)
    }

    pub(super) fn recover_pending(&mut self) -> io::Result<()> {
        self.require_same_root()?;
        let pending: Option<(i64, i64, String)> = self
            .database
            .query_row(
                "SELECT revision,baseline,token FROM pending_restore WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(database_error)?;
        let Some((revision, baseline, token)) = pending else {
            return Ok(());
        };
        if !super::is_hex(&token, 32) {
            return Err(invalid_data("Damaged restore recovery token."));
        }
        let desired = self.revision(revision)?;
        let original = self.revision(baseline)?;
        let before = entries(&original);
        let after = entries(&desired);
        let mut paths: BTreeSet<&str> = before.keys().copied().collect();
        paths.extend(after.keys().copied());
        let mut temporary_paths = BTreeSet::new();
        for file in &original.files {
            temporary_paths.insert(temporary_path(
                &file.path,
                &format!(".openlatex-remove-{token}-{}-{}", file.id, file.object),
            ));
        }
        for file in &desired.files {
            self.open_verified_object(&file.object)?;
            temporary_paths.insert(temporary_path(
                &file.path,
                &format!(".openlatex-write-{token}-{}-{}", file.id, file.object),
            ));
        }
        self.require_known_tree(&paths, &temporary_paths)?;
        for path in &paths {
            let current = self.working_state(path)?;
            let transitional_missing = current == EntryState::Missing
                && matches!(
                    (before.get(path), after.get(path)),
                    (
                        Some(SnapshotEntry::File(_)),
                        Some(SnapshotEntry::Directory(_))
                    ) | (
                        Some(SnapshotEntry::Directory(_)),
                        Some(SnapshotEntry::File(_))
                    )
                );
            let staged_directory = match &current {
                EntryState::Directory { mode } => before.get(path).into_iter().chain(after.get(path)).any(|entry| matches!(entry,SnapshotEntry::Directory(directory) if *mode == (directory.mode | 0o700))),
                _ => false,
            };
            if !transitional_missing
                && !staged_directory
                && !matches_entry(before.get(path).copied(), &current)
                && !matches_entry(after.get(path).copied(), &current)
            {
                return Err(restore_conflict(path));
            }
        }
        for directory in &original.directories {
            if let EntryState::Directory { mode } = self.working_state(&directory.path)? {
                filesystem::create_directory(
                    &self.root_directory,
                    Path::new(&directory.path),
                    mode | 0o700,
                )?;
            }
        }
        for file in &original.files {
            if matches!(after.get(file.path.as_str()), Some(SnapshotEntry::File(_))) {
                continue;
            }
            if matches!(
                self.working_state(&file.path)?,
                EntryState::Directory { .. }
            ) && matches!(
                after.get(file.path.as_str()),
                Some(SnapshotEntry::Directory(_))
            ) {
                continue;
            }
            #[cfg(test)]
            super::fault_tests::boundary("restore.before-delete")?;
            let temporary = format!(".openlatex-remove-{token}-{}-{}", file.id, file.object);
            filesystem::remove_file(
                &self.root_directory,
                Path::new(&file.path),
                &temporary,
                &file.object,
            )?;
            #[cfg(test)]
            super::fault_tests::boundary("restore.file-deleted")?;
        }
        for directory in original.directories.iter().rev().filter(|directory| {
            !matches!(
                after.get(directory.path.as_str()),
                Some(SnapshotEntry::Directory(_))
            )
        }) {
            match self.working_state(&directory.path)? {
                EntryState::Missing => {}
                EntryState::File { .. }
                    if matches!(
                        after.get(directory.path.as_str()),
                        Some(SnapshotEntry::File(_))
                    ) => {}
                EntryState::Directory { .. } => {
                    filesystem::remove_directory(&self.root_directory, Path::new(&directory.path))?
                }
                _ => return Err(restore_conflict(&directory.path)),
            }
        }
        for directory in &desired.directories {
            filesystem::create_directory(
                &self.root_directory,
                Path::new(&directory.path),
                directory.mode | 0o700,
            )?;
        }
        #[cfg(test)]
        super::fault_tests::boundary("restore.directories-staged")?;
        for file in &desired.files {
            let before_hash = match before.get(file.path.as_str()) {
                Some(SnapshotEntry::File(file)) => Some(file.object.as_str()),
                _ => None,
            };
            let mut object = self.open_verified_object(&file.object)?;
            let temporary = format!(".openlatex-write-{token}-{}-{}", file.id, file.object);
            filesystem::publish_file(
                &self.root_directory,
                Path::new(&file.path),
                &mut object,
                &temporary,
                before_hash,
                &file.object,
                file.mode,
            )?;
            #[cfg(test)]
            super::fault_tests::boundary("restore.file-published")?;
        }
        for directory in desired.directories.iter().rev() {
            filesystem::create_directory(
                &self.root_directory,
                Path::new(&directory.path),
                directory.mode,
            )?;
        }
        self.require_same_root()?;
        let desired_paths: BTreeSet<_> = after.keys().copied().collect();
        self.require_known_tree(&desired_paths, &BTreeSet::new())?;
        for (path, expected) in &after {
            if !expected.matches(&self.working_state(path)?) {
                return Err(restore_conflict(path));
            }
        }
        #[cfg(test)]
        super::fault_tests::boundary("restore.before-ack")?;
        self.database
            .execute("DELETE FROM pending_restore WHERE singleton=1", [])
            .map_err(database_error)?;
        File::open(&self.metadata)?.sync_all()?;
        #[cfg(test)]
        super::fault_tests::boundary("restore.after-ack")?;
        Ok(())
    }

    fn require_known_tree(
        &self,
        paths: &BTreeSet<&str>,
        temporary: &BTreeSet<String>,
    ) -> io::Result<()> {
        for entry in super::inspect_project(&self.root)?.entries {
            let path = entry
                .path
                .to_str()
                .ok_or_else(|| invalid_data("Source path is not UTF-8."))?;
            if !paths.contains(path) && !temporary.contains(path) {
                return Err(restore_conflict(path));
            }
        }
        Ok(())
    }

    pub(super) fn open_verified_object(&self, hash: &str) -> io::Result<File> {
        let mut file = self.open_object_for_streaming(hash)?;
        let observed = filesystem::hash_file(&mut file)?;
        if observed != hash {
            return Err(invalid_data(
                "History object content does not match its hash.",
            ));
        }
        file.rewind()?;
        Ok(file)
    }

    // Streaming publishers must verify the hash before making any output visible.
    pub(super) fn open_object_for_streaming(&self, hash: &str) -> io::Result<File> {
        if !super::is_hex(hash, 64) {
            return Err(invalid_data("Invalid history object hash."));
        }
        let relative = Path::new(".openlatex").join("objects").join(hash);
        let file = super::open_relative(&self.root_directory, &self.root, &relative)?;
        if !file.metadata()?.is_file() {
            return Err(invalid_data("A history object is not a regular file."));
        }
        Ok(file)
    }

    pub(super) fn verify_working_revision(&self, revision: &super::Revision) -> io::Result<()> {
        self.require_same_root()?;
        let expected = entries(revision);
        let paths = expected.keys().copied().collect();
        self.require_known_tree(&paths, &BTreeSet::new())?;
        for (path, entry) in expected {
            if !entry.matches(&self.working_state(path)?) {
                return Err(restore_conflict(path));
            }
        }
        Ok(())
    }

    pub(super) fn matches_working_file(&self, file: &SnapshotFile) -> io::Result<bool> {
        Ok(SnapshotEntry::File(file).matches(&self.working_state(&file.path)?))
    }

    fn working_state(&self, path: &str) -> io::Result<EntryState> {
        match filesystem::open_entry(&self.root_directory, Path::new(path)) {
            Ok(mut file) => {
                let metadata = file.metadata()?;
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    metadata.permissions().mode() & 0o777
                };
                #[cfg(not(unix))]
                let mode = 0;
                if metadata.is_dir() {
                    Ok(EntryState::Directory { mode })
                } else {
                    Ok(EntryState::File {
                        hash: filesystem::hash_file(&mut file)?,
                        mode,
                    })
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(EntryState::Missing)
            }
            Err(error) => Err(error),
        }
    }
}

fn restore_conflict(path: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "The project changed externally at {path}; current content and recorded history are preserved. Resolve the conflict before retrying."
        ),
    )
}

fn temporary_path(path: &str, name: &str) -> String {
    Path::new(path)
        .with_file_name(name)
        .to_string_lossy()
        .into_owned()
}
