use super::{
    EVENT_TYPES, History, ProjectSettings, Revision, SnapshotDirectory, SnapshotFile,
    database_error, invalid_data, is_hex, validate_path,
};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{self, Read},
};

pub const MAX_TIMELINE_LIMIT: u32 = 200;

/// Read-only timeline request. A cursor is the last revision number already returned, so the next
/// page continues strictly below it and paging neither repeats nor skips a revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TimelineQuery {
    pub limit: u32,
    #[serde(default)]
    pub cursor: Option<i64>,
    #[serde(default)]
    pub actor: Option<String>,
    #[serde(default)]
    pub event_type: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub file_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineEntry {
    pub number: i64,
    pub actor: String,
    pub label: Option<String>,
    pub created_millis: i64,
    pub event_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelinePage {
    pub entries: Vec<TimelineEntry>,
    pub next_cursor: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedCheckpoint {
    pub number: i64,
    pub actor: String,
    pub label: String,
    pub created_millis: i64,
    pub event_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoricalFile {
    pub revision: i64,
    pub id: String,
    pub path: String,
    pub object: String,
    pub mode: u32,
}

/// Metadata for one side of a file comparison. No textual difference is synthesized; exact bytes
/// are read through the stable identity with [`History::read_file_version`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileVersion {
    pub path: String,
    pub object: String,
    pub size: u64,
    pub mode: u32,
}

/// File changes are matched by stable identity only. A file the application never tracked across a
/// path change therefore appears as an addition and a removal instead of a guessed rename.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChange {
    pub id: String,
    pub before: Option<FileVersion>,
    pub after: Option<FileVersion>,
    pub renamed: bool,
    pub content_changed: bool,
    pub mode_changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryVersion {
    pub path: String,
    pub mode: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryChange {
    pub id: String,
    pub before: Option<DirectoryVersion>,
    pub after: Option<DirectoryVersion>,
    pub renamed: bool,
    pub mode_changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsChange {
    pub before: ProjectSettings,
    pub after: ProjectSettings,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RevisionComparison {
    pub from: i64,
    pub to: i64,
    pub settings: Option<SettingsChange>,
    pub files: Vec<FileChange>,
    pub directories: Vec<DirectoryChange>,
}

impl History {
    pub fn timeline(&self, query: &TimelineQuery) -> io::Result<TimelinePage> {
        if !(1..=MAX_TIMELINE_LIMIT).contains(&query.limit) {
            return Err(invalid_input(
                "Timeline pages must request between 1 and 200 revisions.",
            ));
        }
        if query.cursor.is_some_and(|cursor| cursor < 1) {
            return Err(invalid_input(
                "Timeline cursors are positive revision numbers.",
            ));
        }
        if query.actor.as_deref() == Some("") || query.label.as_deref() == Some("") {
            return Err(invalid_input("Timeline text filters must not be empty."));
        }
        if query
            .event_type
            .as_deref()
            .is_some_and(|event_type| !EVENT_TYPES.contains(&event_type))
        {
            return Err(invalid_input(
                "Timeline event type filters must be recorded history event types.",
            ));
        }
        if let Some(file_id) = query.file_id.as_deref() {
            require_file_id(file_id)?;
        }
        let pattern = query.label.as_deref().map(label_pattern);
        let limit = query.limit as usize;
        let row_limit = i64::try_from(limit + 1).map_err(invalid_data)?;
        let mut statement = self
            .database
            .prepare(
                "SELECT number,actor,label,created_millis,event_type FROM revisions
                 WHERE (?1 IS NULL OR actor=?1)
                   AND (?2 IS NULL OR event_type=?2)
                   AND (?3 IS NULL OR label LIKE ?3 ESCAPE '\\')
                   AND (?4 IS NULL OR EXISTS (SELECT 1 FROM files WHERE files.revision=revisions.number AND files.id=?4))
                   AND (?5 IS NULL OR number<?5)
                 ORDER BY number DESC LIMIT ?6",
            )
            .map_err(database_error)?;
        let rows = statement
            .query_map(
                params![
                    query.actor,
                    query.event_type,
                    pattern,
                    query.file_id,
                    query.cursor,
                    row_limit,
                ],
                read_timeline_entry,
            )
            .map_err(database_error)?;
        let mut entries = Vec::with_capacity(limit + 1);
        for row in rows {
            let entry = row.map_err(database_error)?;
            validate_timeline_entry(&entry)?;
            entries.push(entry);
        }
        let next_cursor = if entries.len() > limit {
            entries.truncate(limit);
            entries.last().map(|entry| entry.number)
        } else {
            None
        };
        Ok(TimelinePage {
            entries,
            next_cursor,
        })
    }

    pub fn named_checkpoints(&self) -> io::Result<Vec<NamedCheckpoint>> {
        let mut statement = self
            .database
            .prepare(
                "SELECT number,actor,label,created_millis,event_type FROM revisions
                 WHERE label IS NOT NULL AND label<>'' ORDER BY number DESC",
            )
            .map_err(database_error)?;
        let rows = statement
            .query_map([], read_timeline_entry)
            .map_err(database_error)?;
        let mut checkpoints = Vec::new();
        for row in rows {
            let entry = row.map_err(database_error)?;
            validate_timeline_entry(&entry)?;
            let Some(label) = entry.label else {
                return Err(invalid_data("Damaged history checkpoint label."));
            };
            checkpoints.push(NamedCheckpoint {
                number: entry.number,
                actor: entry.actor,
                label,
                created_millis: entry.created_millis,
                event_type: entry.event_type,
            });
        }
        Ok(checkpoints)
    }

    /// Every revision that recorded a stable identity, newest first. Deleted files keep their
    /// earlier versions here, and an in-application rename shows one identity at two paths.
    pub fn file_history(&self, file_id: &str) -> io::Result<Vec<HistoricalFile>> {
        require_file_id(file_id)?;
        let mut statement = self
            .database
            .prepare(
                "SELECT files.revision,files.path,files.object,files.mode
                 FROM files JOIN revisions ON revisions.number=files.revision
                 WHERE files.id=?1 ORDER BY files.revision DESC",
            )
            .map_err(database_error)?;
        let rows = statement
            .query_map([file_id], |row| {
                Ok(HistoricalFile {
                    revision: row.get(0)?,
                    id: file_id.to_owned(),
                    path: row.get(1)?,
                    object: row.get(2)?,
                    mode: row.get(3)?,
                })
            })
            .map_err(database_error)?;
        let mut versions = Vec::new();
        for row in rows {
            let file = row.map_err(database_error)?;
            validate_stored_file(&file.path, &file.object, file.mode)?;
            if file.revision < 1 {
                return Err(invalid_data("Damaged history revision number."));
            }
            versions.push(file);
        }
        Ok(versions)
    }

    /// Exact historical bytes for a stable identity, verified against the recorded hash. The
    /// working tree is never read or written.
    pub fn read_file_version(
        &self,
        revision: i64,
        file_id: &str,
    ) -> io::Result<(HistoricalFile, Vec<u8>)> {
        require_file_id(file_id)?;
        let stored = self
            .database
            .query_row(
                "SELECT files.path,files.object,files.mode
                 FROM files JOIN revisions ON revisions.number=files.revision
                 WHERE files.revision=?1 AND files.id=?2",
                params![revision, file_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, u32>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(database_error)?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "The requested file identity is not recorded in that revision.",
                )
            })?;
        let (path, object, mode) = stored;
        validate_stored_file(&path, &object, mode)?;
        let mut verified = self.open_verified_object(&object)?;
        let mut bytes = Vec::new();
        verified.read_to_end(&mut bytes)?;
        Ok((
            HistoricalFile {
                revision,
                id: file_id.to_owned(),
                path,
                object,
                mode,
            },
            bytes,
        ))
    }

    pub fn compare_revisions(&self, from: i64, to: i64) -> io::Result<RevisionComparison> {
        let before = self.revision(from)?;
        let after = self.revision(to)?;
        let settings = if before.settings == after.settings {
            None
        } else {
            Some(SettingsChange {
                before: before.settings.clone(),
                after: after.settings.clone(),
            })
        };
        Ok(RevisionComparison {
            from,
            to,
            settings,
            files: self.compare_files(&before, &after)?,
            directories: compare_directories(&before, &after),
        })
    }

    fn compare_files(&self, before: &Revision, after: &Revision) -> io::Result<Vec<FileChange>> {
        let before_files = file_map(&before.files);
        let after_files = file_map(&after.files);
        let mut identities: Vec<&str> = before_files
            .keys()
            .copied()
            .chain(after_files.keys().copied())
            .collect();
        identities.sort_unstable();
        identities.dedup();
        let mut sizes: BTreeMap<String, u64> = BTreeMap::new();
        let mut changes = Vec::new();
        for id in identities {
            let old = before_files.get(id).copied();
            let new = after_files.get(id).copied();
            let (mut renamed, mut content_changed, mut mode_changed) = (false, false, false);
            if let (Some(old), Some(new)) = (old, new) {
                renamed = old.path != new.path;
                content_changed = old.object != new.object;
                mode_changed = old.mode != new.mode;
                if !(renamed || content_changed || mode_changed) {
                    continue;
                }
            }
            let before_version = old
                .map(|file| self.file_version(file, &mut sizes))
                .transpose()?;
            let after_version = new
                .map(|file| self.file_version(file, &mut sizes))
                .transpose()?;
            changes.push(FileChange {
                id: id.to_owned(),
                before: before_version,
                after: after_version,
                renamed,
                content_changed,
                mode_changed,
            });
        }
        changes.sort_by(|left, right| {
            change_path(left)
                .cmp(change_path(right))
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(changes)
    }

    fn file_version(
        &self,
        file: &SnapshotFile,
        sizes: &mut BTreeMap<String, u64>,
    ) -> io::Result<FileVersion> {
        let size = match sizes.get(&file.object) {
            Some(size) => *size,
            None => {
                let size = self.open_verified_object(&file.object)?.metadata()?.len();
                sizes.insert(file.object.clone(), size);
                size
            }
        };
        Ok(FileVersion {
            path: file.path.clone(),
            object: file.object.clone(),
            size,
            mode: file.mode,
        })
    }
}

fn read_timeline_entry(row: &Row<'_>) -> rusqlite::Result<TimelineEntry> {
    Ok(TimelineEntry {
        number: row.get(0)?,
        actor: row.get(1)?,
        label: row.get(2)?,
        created_millis: row.get(3)?,
        event_type: row.get(4)?,
    })
}

fn validate_timeline_entry(entry: &TimelineEntry) -> io::Result<()> {
    if entry.number < 1
        || entry.actor.is_empty()
        || !EVENT_TYPES.contains(&entry.event_type.as_str())
    {
        return Err(invalid_data("Damaged history revision metadata."));
    }
    Ok(())
}

fn validate_stored_file(path: &str, object: &str, mode: u32) -> io::Result<()> {
    validate_path(path)?;
    if !is_hex(object, 64) || mode > 0o777 {
        return Err(invalid_data("Damaged historical file metadata."));
    }
    Ok(())
}

fn require_file_id(file_id: &str) -> io::Result<()> {
    if is_hex(file_id, 32) {
        Ok(())
    } else {
        Err(invalid_input(
            "File identities are 32 lowercase hexadecimal characters.",
        ))
    }
}

fn label_pattern(text: &str) -> String {
    let mut pattern = String::with_capacity(text.len() + 2);
    pattern.push('%');
    for character in text.chars() {
        if matches!(character, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    pattern.push('%');
    pattern
}

fn file_map(files: &[SnapshotFile]) -> BTreeMap<&str, &SnapshotFile> {
    files.iter().map(|file| (file.id.as_str(), file)).collect()
}

fn change_path(change: &FileChange) -> &str {
    change
        .after
        .as_ref()
        .or(change.before.as_ref())
        .map_or("", |version| version.path.as_str())
}

fn compare_directories(before: &Revision, after: &Revision) -> Vec<DirectoryChange> {
    let before_directories: BTreeMap<&str, &SnapshotDirectory> = before
        .directories
        .iter()
        .map(|directory| (directory.id.as_str(), directory))
        .collect();
    let after_directories: BTreeMap<&str, &SnapshotDirectory> = after
        .directories
        .iter()
        .map(|directory| (directory.id.as_str(), directory))
        .collect();
    let mut identities: Vec<&str> = before_directories
        .keys()
        .copied()
        .chain(after_directories.keys().copied())
        .collect();
    identities.sort_unstable();
    identities.dedup();
    let mut changes = Vec::new();
    for id in identities {
        let old = before_directories.get(id).copied();
        let new = after_directories.get(id).copied();
        let (mut renamed, mut mode_changed) = (false, false);
        if let (Some(old), Some(new)) = (old, new) {
            renamed = old.path != new.path;
            mode_changed = old.mode != new.mode;
            if !(renamed || mode_changed) {
                continue;
            }
        }
        changes.push(DirectoryChange {
            id: id.to_owned(),
            before: old.map(|directory| DirectoryVersion {
                path: directory.path.clone(),
                mode: directory.mode,
            }),
            after: new.map(|directory| DirectoryVersion {
                path: directory.path.clone(),
                mode: directory.mode,
            }),
            renamed,
            mode_changed,
        });
    }
    changes.sort_by(|left, right| {
        directory_change_path(left)
            .cmp(directory_change_path(right))
            .then_with(|| left.id.cmp(&right.id))
    });
    changes
}

fn directory_change_path(change: &DirectoryChange) -> &str {
    change
        .after
        .as_ref()
        .or(change.before.as_ref())
        .map_or("", |version| version.path.as_str())
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
