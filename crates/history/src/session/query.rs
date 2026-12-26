use super::{Command, EditingSession, Reply, SaveState, Worker, lock};
use crate::{
    HistoricalFile, ProjectSettings, RevisionComparison, SnapshotFile, TimelinePage, TimelineQuery,
};
use openlatex_document::{Projection, project};
use serde::Serialize;
use std::{io, path::PathBuf, sync::atomic::AtomicBool};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub files: Vec<SnapshotFile>,
    pub settings: ProjectSettings,
    pub state: SaveState,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentView {
    pub file_id: String,
    pub source: String,
    pub projection: Projection,
    pub state: SaveState,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoricalPreview {
    pub file: HistoricalFile,
    pub bytes: Vec<u8>,
    pub total_bytes: u64,
    pub truncated: bool,
}

pub(super) enum Query {
    Info(Reply<SessionInfo>),
    Document(String, Reply<DocumentView>),
    Timeline(TimelineQuery, Reply<TimelinePage>),
    HistoricalPreview(i64, String, Reply<HistoricalPreview>),
    Compare(i64, i64, Reply<RevisionComparison>),
    Name(String, Reply<i64>),
    SourceZip(i64, PathBuf, Reply<()>),
    Pdf(String, Reply<Vec<u8>>),
}

impl EditingSession {
    pub fn info(&self) -> io::Result<SessionInfo> {
        self.request(|reply| Command::Query(Query::Info(reply)))
    }
    pub fn document(&self, id: &str) -> io::Result<DocumentView> {
        self.request(|reply| Command::Query(Query::Document(id.to_owned(), reply)))
    }
    pub fn timeline(&self, query: TimelineQuery) -> io::Result<TimelinePage> {
        self.request(|reply| Command::Query(Query::Timeline(query, reply)))
    }
    pub fn historical_preview(&self, revision: i64, id: &str) -> io::Result<HistoricalPreview> {
        self.request(|reply| {
            Command::Query(Query::HistoricalPreview(revision, id.to_owned(), reply))
        })
    }
    pub fn compare_revisions(&self, from: i64, to: i64) -> io::Result<RevisionComparison> {
        self.request(|reply| Command::Query(Query::Compare(from, to, reply)))
    }
    pub fn name_checkpoint(&self, label: &str) -> io::Result<i64> {
        self.request(|reply| Command::Query(Query::Name(label.to_owned(), reply)))
    }
    pub fn export_source_zip(&self, revision: i64, destination: PathBuf) -> io::Result<()> {
        self.request(|reply| Command::Query(Query::SourceZip(revision, destination, reply)))
    }
    pub fn read_pdf(&self, id: &str) -> io::Result<Vec<u8>> {
        self.request(|reply| Command::Query(Query::Pdf(id.to_owned(), reply)))
    }
}

impl Worker {
    pub(super) fn query(&mut self, query: Query) {
        match query {
            Query::Info(reply) => {
                let result = lock(&self.shared).map(|shared| SessionInfo {
                    files: shared.files.clone(),
                    settings: self.revision.settings.clone(),
                    state: shared.save.clone(),
                });
                let _ = reply.send(result);
            }
            Query::Document(id, reply) => {
                let result = self.read(&id).and_then(|source| {
                    let projection = project(&source, self.accepted);
                    let state = lock(&self.shared)?.save.clone();
                    Ok(DocumentView {
                        file_id: id,
                        source,
                        projection,
                        state,
                    })
                });
                let _ = reply.send(result);
            }
            Query::Timeline(query, reply) => {
                let _ = reply.send(self.history.timeline(&query));
            }
            Query::HistoricalPreview(revision, id, reply) => {
                let result = (|| {
                    use std::io::Read;
                    let recorded = self.history.revision(revision)?;
                    let file = recorded
                        .files
                        .into_iter()
                        .find(|file| file.id == id)
                        .ok_or_else(|| {
                            std::io::Error::new(
                                std::io::ErrorKind::NotFound,
                                "This file is not present in the selected revision.",
                            )
                        })?;
                    let object = self.history.open_verified_object(&file.object)?;
                    let total_bytes = object.metadata()?.len();
                    let mut bytes = Vec::with_capacity((total_bytes.min(4 * 1024 * 1024)) as usize);
                    object.take(4 * 1024 * 1024).read_to_end(&mut bytes)?;
                    Ok(HistoricalPreview {
                        file: HistoricalFile {
                            revision,
                            id: file.id,
                            path: file.path,
                            object: file.object,
                            mode: file.mode,
                        },
                        bytes,
                        total_bytes,
                        truncated: total_bytes > 4 * 1024 * 1024,
                    })
                })();
                let _ = reply.send(result);
            }
            Query::Compare(from, to, reply) => {
                let _ = reply.send(self.history.compare_revisions(from, to));
            }
            Query::Name(label, reply) => {
                let result = (|| {
                    if label.trim().is_empty()
                        || label.len() > 256
                        || label.chars().any(char::is_control)
                    {
                        return Err(super::input_error(
                            "Enter a checkpoint name of 1 to 256 bytes without control characters.",
                        ));
                    }
                    self.checkpoint(crate::FlushReason::Save, true)?;
                    let number =
                        self.history
                            .capture(&self.revision.settings, &self.actor, Some(&label))?;
                    self.revision = self.history.revision(number)?;
                    lock(&self.shared)?.save.checkpoint = number;
                    Ok(number)
                })();
                let _ = reply.send(result);
            }
            Query::SourceZip(revision, destination, reply) => {
                let result = (|| {
                    self.checkpoint(crate::FlushReason::Save, true)?;
                    let revision = if revision == 0 {
                        self.revision.number
                    } else {
                        revision
                    };
                    self.history
                        .export_source_zip(revision, &destination, &AtomicBool::new(false))
                })();
                let _ = reply.send(result);
            }
            Query::Pdf(id, reply) => {
                let result = (|| {
                    use std::io::Read;
                    let file = self
                        .revision
                        .files
                        .iter()
                        .find(|file| {
                            file.id == id && file.path.to_ascii_lowercase().ends_with(".pdf")
                        })
                        .ok_or_else(|| super::input_error("Choose a PDF file in this project."))?;
                    let object = self.history.open_verified_object(&file.object)?;
                    let length = object.metadata()?.len();
                    if length > 128 * 1024 * 1024 {
                        return Err(super::input_error(
                            "This PDF exceeds the 128 MiB viewing limit.",
                        ));
                    }
                    let mut bytes = Vec::new();
                    bytes
                        .try_reserve_exact(length as usize)
                        .map_err(std::io::Error::other)?;
                    object.take(128 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
                    if bytes.len() > 128 * 1024 * 1024 {
                        return Err(super::input_error(
                            "The PDF grew beyond the viewing limit while loading.",
                        ));
                    }
                    if !bytes.starts_with(b"%PDF-") {
                        return Err(super::input_error(
                            "The selected file does not contain a PDF header.",
                        ));
                    }
                    Ok(bytes)
                })();
                let _ = reply.send(result);
            }
        }
    }
}
