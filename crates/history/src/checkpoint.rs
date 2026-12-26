use super::{History, Revision, database_error, invalid_data, new_identity};
use rusqlite::params;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Write},
    time::{SystemTime, UNIX_EPOCH},
};

/// Accepted editor bytes for one historical source file, borrowed from the caller's buffer.
pub struct CheckpointFile<'a> {
    pub file_id: &'a str,
    pub contents: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum FlushReason {
    Automatic,
    Save,
    FileSwitch,
    Close,
}

impl FlushReason {
    pub fn event_type(self) -> &'static str {
        match self {
            Self::Automatic => "autosave",
            Self::Save => "save",
            Self::FileSwitch => "file_switch",
            Self::Close => "close",
        }
    }
}

fn content_hash(contents: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(contents);
    format!("{:x}", digest.finalize())
}

fn is_unchanged(base: &Revision, file_id: &str, hash: &str) -> bool {
    base.files
        .iter()
        .any(|file| file.id == file_id && file.object == hash)
}

fn stale_base() -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        "The checkpoint base is no longer the latest history revision; newer durable work is preserved.",
    )
}

impl History {
    pub fn latest_revision(&self) -> io::Result<Option<Revision>> {
        let latest = self
            .database
            .query_row("SELECT MAX(number) FROM revisions", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .map_err(database_error)?;
        latest.map(|number| self.revision(number)).transpose()
    }

    pub fn checkpoint_files(
        &mut self,
        expected_base: i64,
        changes: &[CheckpointFile<'_>],
        actor: &str,
        reason: FlushReason,
    ) -> io::Result<i64> {
        self.require_same_root()?;
        self.recover_pending()?;
        if actor.is_empty() {
            return Err(invalid_data(
                "A named actor is required to checkpoint accepted edits.",
            ));
        }
        let Some(base) = self.latest_revision()? else {
            return Err(stale_base());
        };
        if base.number != expected_base {
            return Err(stale_base());
        }
        let mut provided: Vec<(&str, &[u8], String)> = Vec::with_capacity(changes.len());
        for change in changes {
            let known = base.files.iter().any(|file| file.id == change.file_id);
            if !known {
                return Err(invalid_data(
                    "Checkpoint file identity is not part of its base revision.",
                ));
            }
            let duplicate = provided.iter().any(|entry| entry.0 == change.file_id);
            if duplicate {
                return Err(invalid_data("Checkpoint file identities must be unique."));
            }
            let hash = content_hash(change.contents);
            provided.push((change.file_id, change.contents, hash));
        }
        self.verify_working_revision(&base)?;
        let unchanged = provided
            .iter()
            .all(|entry| is_unchanged(&base, entry.0, &entry.2));
        if unchanged {
            let mut verified = std::collections::BTreeSet::new();
            for file in &base.files {
                if verified.insert(file.object.as_str()) {
                    self.open_verified_object(&file.object)?;
                }
            }
            return Ok(base.number);
        }
        let mut replaced: BTreeMap<&str, &str> = BTreeMap::new();
        let mut frozen: BTreeMap<&str, &[u8]> = BTreeMap::new();
        for (file_id, contents, hash) in &provided {
            replaced.insert(*file_id, hash.as_str());
            if !is_unchanged(&base, file_id, hash) {
                frozen.insert(hash.as_str(), *contents);
            }
        }
        let objects = self.metadata.join("objects");
        for (hash, contents) in frozen {
            let object = objects.join(hash);
            match object.symlink_metadata() {
                Ok(_) => {
                    self.open_verified_object(hash)?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let mut temporary = tempfile::NamedTempFile::new_in(&objects)?;
                    temporary.write_all(contents)?;
                    temporary.as_file().sync_all()?;
                    #[cfg(test)]
                    super::fault_tests::boundary("checkpoint.object-synced")?;
                    match temporary.persist_noclobber(&object) {
                        Ok(_) => {}
                        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                            self.open_verified_object(hash)?;
                        }
                        Err(error) => return Err(error.error),
                    }
                }
                Err(error) => return Err(error),
            }
        }
        File::open(&objects)?.sync_all()?;
        #[cfg(test)]
        super::fault_tests::boundary("checkpoint.objects-synced")?;
        let created_millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis();
        let created_millis = i64::try_from(created_millis).map_err(invalid_data)?;
        let settings = serde_json::to_string(&base.settings).map_err(invalid_data)?;
        let token = new_identity()?;
        self.require_same_root()?;
        let transaction = self.database.transaction().map_err(database_error)?;
        transaction
            .execute(
                "INSERT INTO revisions (actor,label,created_millis,settings,event_type) VALUES (?1,NULL,?2,?3,?4)",
                params![actor, created_millis, settings, reason.event_type()],
            )
            .map_err(database_error)?;
        let number = transaction.last_insert_rowid();
        {
            let mut insert_file = transaction
                .prepare("INSERT INTO files (revision,id,path,object,mode) VALUES (?1,?2,?3,?4,?5)")
                .map_err(database_error)?;
            for file in &base.files {
                let object = match replaced.get(file.id.as_str()) {
                    Some(hash) => *hash,
                    None => file.object.as_str(),
                };
                insert_file
                    .execute(params![number, file.id, file.path, object, file.mode])
                    .map_err(database_error)?;
            }
            let mut insert_directory = transaction
                .prepare("INSERT INTO directories (revision,id,path,mode) VALUES (?1,?2,?3,?4)")
                .map_err(database_error)?;
            for directory in &base.directories {
                insert_directory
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
                params![number, base.number, token],
            )
            .map_err(database_error)?;
        #[cfg(test)]
        super::fault_tests::boundary("checkpoint.before-commit")?;
        transaction.commit().map_err(database_error)?;
        #[cfg(test)]
        super::fault_tests::boundary("checkpoint.intent-committed")?;
        self.recover_pending()?;
        #[cfg(test)]
        super::fault_tests::boundary("checkpoint.after-materialize")?;
        Ok(number)
    }
}
