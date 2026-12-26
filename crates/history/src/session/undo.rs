use super::{Worker, input_error, lock};
use openlatex_document::{NodeKind, Projection, SourcePatch, project, utf16_to_utf8};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io, ops::Range, time::Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditOrigin {
    Source,
    Visual,
    Page,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeEdit {
    pub file_id: String,
    pub expected_revision: u64,
    pub source_hash: [u8; 32],
    pub node_id: usize,
    pub replacement: String,
    pub origin: EditOrigin,
    pub group: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeReplacement {
    pub node_id: usize,
    pub replacement: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeBatch {
    pub file_id: String,
    pub expected_revision: u64,
    pub source_hash: [u8; 32],
    pub replacements: Vec<NodeReplacement>,
    pub origin: EditOrigin,
    pub group: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FormatRange {
    pub node_id: usize,
    pub from: usize,
    pub to: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FormatEdit {
    pub file_id: String,
    pub expected_revision: u64,
    pub source_hash: [u8; 32],
    pub kind: NodeKind,
    pub ranges: Vec<FormatRange>,
    pub group: String,
}

pub(super) enum Action {
    Text {
        id: String,
        range: Range<usize>,
        replacement: String,
        group: Option<String>,
        origin: EditOrigin,
    },
    Node(NodeEdit),
    Nodes(NodeBatch),
    Format(FormatEdit),
    Undo,
    Redo,
}

struct AppliedEdit {
    id: String,
    start: usize,
    removed: Vec<u8>,
    inserted: Vec<u8>,
}

struct Group {
    id: Option<String>,
    origin: EditOrigin,
    edits: Vec<AppliedEdit>,
}

#[derive(Default)]
pub(super) struct Journal {
    groups: Vec<Group>,
    cursor: usize,
}

impl Journal {
    pub(super) fn availability(&self) -> (bool, bool) {
        (self.cursor > 0, self.cursor < self.groups.len())
    }
}

impl Worker {
    pub(super) fn projection(&mut self, id: &str) -> io::Result<Projection> {
        let revision = self.accepted;
        let buffer = self.load(id)?;
        let source = std::str::from_utf8(&buffer.bytes).map_err(io::Error::other)?;
        Ok(project(source, revision))
    }

    pub(super) fn apply_action(
        &mut self,
        expected: u64,
        generation: u64,
        action: Action,
    ) -> io::Result<u64> {
        if lock(&self.shared)?
            .rejected_visible
            .is_some_and(|rejected| generation > rejected)
        {
            return Err(input_error(
                "This edit follows rejected displayed text; reset and reconcile the display first.",
            ));
        }
        if expected != self.accepted {
            return Err(input_error(
                "The edit is based on a stale accepted revision.",
            ));
        }
        match action {
            Action::Text {
                id,
                range,
                replacement,
                group,
                origin,
            } => {
                let buffer = self.load(&id)?;
                let text = std::str::from_utf8(&buffer.bytes).map_err(io::Error::other)?;
                if range.start > range.end {
                    return Err(input_error("The edit range is reversed."));
                }
                let start = utf16_to_utf8(text, range.start).map_err(io::Error::other)?;
                let end = start
                    + utf16_to_utf8(&text[start..], range.end - range.start)
                        .map_err(io::Error::other)?;
                self.apply_patch(
                    id,
                    SourcePatch {
                        span: start..end,
                        replacement,
                    },
                    group,
                    origin,
                )?;
            }
            Action::Node(edit) => {
                let projection = self.projection(&edit.file_id)?;
                if projection.source_hash != edit.source_hash {
                    return Err(input_error(
                        "The projected source changed. Refresh before editing.",
                    ));
                }
                let patch = projection
                    .edit_patch(edit.node_id, &edit.replacement)
                    .map_err(io::Error::other)?;
                self.apply_patch(edit.file_id, patch, Some(edit.group), edit.origin)?;
            }
            Action::Nodes(edit) => {
                let projection = self.projection(&edit.file_id)?;
                if projection.source_hash != edit.source_hash {
                    return Err(input_error(
                        "The projected source changed. Refresh before editing.",
                    ));
                }
                let patches = edit
                    .replacements
                    .iter()
                    .map(|replacement| {
                        projection
                            .edit_patch(replacement.node_id, &replacement.replacement)
                            .map_err(io::Error::other)
                    })
                    .collect::<io::Result<Vec<_>>>()?;
                self.apply_patches(edit.file_id, patches, Some(edit.group), edit.origin)?;
            }
            Action::Format(edit) => {
                let projection = self.projection(&edit.file_id)?;
                if projection.source_hash != edit.source_hash {
                    return Err(input_error(
                        "The projected source changed. Refresh before editing.",
                    ));
                }
                let buffer = self.load(&edit.file_id)?;
                let source = std::str::from_utf8(&buffer.bytes).map_err(io::Error::other)?;
                let patches = edit
                    .ranges
                    .iter()
                    .map(|range| {
                        projection
                            .format_patch(source, range.node_id, range.from..range.to, edit.kind)
                            .map_err(io::Error::other)
                    })
                    .collect::<io::Result<Vec<_>>>()?;
                self.apply_patches(edit.file_id, patches, Some(edit.group), EditOrigin::Visual)?;
            }
            Action::Undo => self.replay(false)?,
            Action::Redo => self.replay(true)?,
        }
        self.accepted = generation;
        if self.deadline.is_none() {
            self.deadline = Some(Instant::now() + self.auto_interval);
        }
        Ok(generation)
    }

    fn apply_patch(
        &mut self,
        id: String,
        patch: SourcePatch,
        group: Option<String>,
        origin: EditOrigin,
    ) -> io::Result<()> {
        self.apply_patches(id, vec![patch], group, origin)
    }

    fn apply_patches(
        &mut self,
        id: String,
        mut patches: Vec<SourcePatch>,
        group: Option<String>,
        origin: EditOrigin,
    ) -> io::Result<()> {
        if patches.is_empty() || patches.len() > 256 {
            return Err(input_error(
                "An action must contain 1 to 256 source patches.",
            ));
        }
        if group.as_ref().is_some_and(|group| {
            group.is_empty() || group.len() > 128 || group.chars().any(char::is_control)
        }) {
            return Err(input_error(
                "An action group must contain 1 to 128 bytes without control characters.",
            ));
        }
        patches.sort_unstable_by(|left, right| {
            right
                .span
                .start
                .cmp(&left.span.start)
                .then_with(|| right.span.end.cmp(&left.span.end))
        });
        for pair in patches.windows(2) {
            if pair[1].span.end > pair[0].span.start || pair[1].span.start == pair[0].span.start {
                return Err(input_error(
                    "Visual action targets overlap. Select independent literal regions.",
                ));
            }
        }
        let buffer = self.load(&id)?;
        let source = std::str::from_utf8(&buffer.bytes).map_err(io::Error::other)?;
        let mut growth = 0usize;
        for patch in &patches {
            if patch.span.start > patch.span.end
                || !source.is_char_boundary(patch.span.start)
                || !source.is_char_boundary(patch.span.end)
            {
                return Err(input_error("A source patch has an invalid range."));
            }
            growth = growth
                .checked_add(patch.replacement.len().saturating_sub(patch.span.len()))
                .ok_or_else(|| input_error("The source action exceeds available memory."))?;
        }
        buffer.bytes.try_reserve(growth).map_err(io::Error::other)?;
        let mut edits = Vec::new();
        edits.try_reserve(patches.len()).map_err(io::Error::other)?;
        for patch in patches {
            let mut removed = Vec::new();
            removed
                .try_reserve(patch.span.len())
                .map_err(io::Error::other)?;
            removed.extend_from_slice(&buffer.bytes[patch.span.clone()]);
            edits.push(AppliedEdit {
                id: id.clone(),
                start: patch.span.start,
                removed,
                inserted: patch.replacement.into_bytes(),
            });
        }
        let merge = self.journal.cursor == self.journal.groups.len()
            && group.is_some()
            && self
                .journal
                .groups
                .last()
                .is_some_and(|previous| previous.id == group && previous.origin == origin);
        if merge {
            self.journal
                .groups
                .last_mut()
                .expect("action group exists")
                .edits
                .try_reserve(edits.len())
                .map_err(io::Error::other)?;
        } else {
            self.journal
                .groups
                .try_reserve(1)
                .map_err(io::Error::other)?;
        }
        self.journal.groups.truncate(self.journal.cursor);
        let buffer = self
            .buffers
            .get_mut(&id)
            .expect("the patch buffer was validated");
        for edit in &edits {
            drop(buffer.bytes.splice(
                edit.start..edit.start + edit.removed.len(),
                edit.inserted.iter().copied(),
            ));
        }
        buffer.dirty = true;
        if merge {
            self.journal
                .groups
                .last_mut()
                .expect("action group exists")
                .edits
                .extend(edits);
        } else {
            self.journal.groups.push(Group {
                id: group,
                origin,
                edits,
            });
        }
        self.journal.cursor = self.journal.groups.len();
        Ok(())
    }

    fn replay(&mut self, redo: bool) -> io::Result<()> {
        let index = if redo {
            if self.journal.cursor == self.journal.groups.len() {
                return Err(input_error("There is no action to redo."));
            }
            self.journal.cursor
        } else {
            self.journal
                .cursor
                .checked_sub(1)
                .ok_or_else(|| input_error("There is no action to undo."))?
        };
        let group = &self.journal.groups[index];
        let mut staged: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
        for edit in &group.edits {
            if !staged.contains_key(edit.id.as_str()) {
                let buffer = self
                    .buffers
                    .get(&edit.id)
                    .ok_or_else(|| io::Error::other("An undo buffer is unavailable."))?;
                staged.insert(&edit.id, buffer.bytes.clone());
            }
        }
        let apply = |edit: &AppliedEdit, staged: &mut BTreeMap<&str, Vec<u8>>| -> io::Result<()> {
            let bytes = staged
                .get_mut(edit.id.as_str())
                .ok_or_else(|| io::Error::other("An undo buffer is unavailable."))?;
            let (removed, inserted) = if redo {
                (&edit.removed, &edit.inserted)
            } else {
                (&edit.inserted, &edit.removed)
            };
            if bytes.get(edit.start..edit.start + removed.len()) != Some(removed.as_slice()) {
                return Err(input_error(
                    "The undo target changed. Preserve current work before restoring history.",
                ));
            }
            bytes
                .try_reserve(inserted.len().saturating_sub(removed.len()))
                .map_err(io::Error::other)?;
            drop(bytes.splice(
                edit.start..edit.start + removed.len(),
                inserted.iter().copied(),
            ));
            Ok(())
        };
        if redo {
            for edit in &group.edits {
                apply(edit, &mut staged)?;
            }
        } else {
            for edit in group.edits.iter().rev() {
                apply(edit, &mut staged)?;
            }
        }
        for (id, bytes) in staged {
            let buffer = self
                .buffers
                .get_mut(id)
                .expect("all staged buffers were validated");
            buffer.bytes = bytes;
            buffer.dirty = true;
        }
        self.journal.cursor = if redo { index + 1 } else { index };
        Ok(())
    }
}
