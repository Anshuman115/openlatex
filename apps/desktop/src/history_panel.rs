//! Version list, read-only previews and comparison with the current version.

use crate::theme::Palette;
use eframe::egui::{self, RichText, Ui};
use openlatex_history::{
    HistoricalPreview, RevisionComparison, SnapshotFile, TimelineEntry, TimelinePage, TimelineQuery,
};

const PAGE: u32 = 30;
const ACTIVITIES: [(&str, &str); 7] = [
    ("", "All activity"),
    ("snapshot", "Snapshot"),
    ("autosave", "Automatic save"),
    ("save", "Save"),
    ("restore", "Restore"),
    ("file_switch", "File switch"),
    ("close", "Close"),
];

pub enum Action {
    Load {
        query: TimelineQuery,
        reset: bool,
    },
    Inspect(i64),
    Name(String),
    Export(i64),
    Restore {
        file: String,
        text: String,
        revision: i64,
    },
    Close,
}

struct Preview {
    file: String,
    revision: i64,
    path: String,
    /// `None` for a binary file.
    text: Option<String>,
    size: u64,
    truncated: bool,
}

#[derive(Default)]
pub struct HistoryPanel {
    entries: Vec<TimelineEntry>,
    cursor: Option<i64>,
    actor: String,
    label: String,
    activity: &'static str,
    file_only: bool,
    name: String,
    selected: Option<i64>,
    comparison: Option<RevisionComparison>,
    preview: Option<Preview>,
    /// Checkpoint the list was loaded for.
    loaded: Option<i64>,
    /// Identifies the newest request; answers to older ones are ignored.
    pub request: u64,
    pub pending: bool,
    pub error: Option<String>,
}

fn field(ui: &mut Ui, label: &str, value: &mut String, hint: &str) -> egui::Response {
    let label = ui.label(label);
    ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(hint)
            .desired_width(f32::INFINITY),
    )
    .labelled_by(label.id)
}

/// Local date and time of a timestamp in milliseconds.
fn local_time(millis: i64) -> String {
    let seconds: libc::time_t = millis.div_euclid(1000);
    let mut parts = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: both pointers are valid for the call, and `parts` is read only after success.
    let parts = unsafe {
        if libc::localtime_r(&seconds, parts.as_mut_ptr()).is_null() {
            return String::new();
        }
        parts.assume_init()
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        parts.tm_year + 1900,
        parts.tm_mon + 1,
        parts.tm_mday,
        parts.tm_hour,
        parts.tm_min,
        parts.tm_sec
    )
}

impl HistoryPanel {
    pub fn loaded(&mut self, page: TimelinePage, reset: bool) {
        if reset {
            self.entries.clear();
        }
        self.entries.extend(page.entries);
        self.cursor = page.next_cursor;
    }

    pub fn inspected(&mut self, comparison: RevisionComparison) {
        self.comparison = Some(comparison);
    }

    pub fn previewed(&mut self, preview: HistoricalPreview) {
        let text = match String::from_utf8(preview.bytes) {
            Ok(text) => Some(text),
            // A shortened preview may end inside a character.
            Err(error) if preview.truncated && error.utf8_error().error_len().is_none() => {
                let end = error.utf8_error().valid_up_to();
                let mut bytes = error.into_bytes();
                bytes.truncate(end);
                String::from_utf8(bytes).ok()
            }
            Err(_) => None,
        };
        self.preview = Some(Preview {
            file: preview.file.id,
            revision: preview.file.revision,
            path: preview.file.path,
            text: text.filter(|text| !text.contains('\0')),
            size: preview.total_bytes,
            truncated: preview.truncated,
        });
    }

    pub fn named(&mut self) {
        self.name.clear();
    }

    fn query(&self, cursor: Option<i64>, active: Option<&SnapshotFile>) -> TimelineQuery {
        let filled = |text: &str| (!text.is_empty()).then(|| text.to_owned());
        TimelineQuery {
            limit: PAGE,
            cursor,
            actor: filled(&self.actor),
            event_type: filled(self.activity),
            label: filled(&self.label),
            file_id: active
                .filter(|_| self.file_only)
                .map(|file| file.id.clone()),
        }
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        checkpoint: i64,
        active: Option<&SnapshotFile>,
    ) -> Vec<Action> {
        let mut out = Vec::new();
        if self.loaded != Some(checkpoint) {
            self.loaded = Some(checkpoint);
            out.push(Action::Load {
                query: self.query(None, active),
                reset: true,
            });
        }
        ui.horizontal(|ui| {
            ui.heading("History");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Close history").clicked() {
                    out.push(Action::Close);
                }
            });
        });
        let named = field(ui, "Checkpoint name", &mut self.name, "Before submission");
        let entered = named.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let ready = !self.pending && !self.name.trim().is_empty() && self.name.len() <= 256;
        if ui
            .add_enabled(ready, egui::Button::new("Name current version"))
            .clicked()
            || (entered && ready)
        {
            out.push(Action::Name(self.name.clone()));
        }
        ui.separator();
        field(ui, "Author", &mut self.actor, "All authors");
        field(ui, "Checkpoint contains", &mut self.label, "All names");
        let shown = ACTIVITIES
            .iter()
            .find(|(value, _)| *value == self.activity)
            .map_or("", |(_, name)| name);
        egui::ComboBox::from_label("Activity")
            .selected_text(shown)
            .show_ui(ui, |ui| {
                for (value, name) in ACTIVITIES {
                    ui.selectable_value(&mut self.activity, value, name);
                }
            });
        ui.add_enabled(
            active.is_some(),
            egui::Checkbox::new(&mut self.file_only, "Current file only"),
        );
        if ui
            .add_enabled(!self.pending, egui::Button::new("Filter"))
            .clicked()
        {
            out.push(Action::Load {
                query: self.query(None, active),
                reset: true,
            });
        }
        if let Some(error) = &self.error {
            ui.colored_label(palette.error, error);
        }
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt("history-versions")
            .auto_shrink(false)
            .show(ui, |ui| self.versions(ui, palette, active, &mut out));
        out
    }

    fn versions(
        &self,
        ui: &mut Ui,
        palette: &Palette,
        active: Option<&SnapshotFile>,
        out: &mut Vec<Action>,
    ) {
        for entry in &self.entries {
            let title = entry
                .label
                .clone()
                .unwrap_or_else(|| format!("Version {}", entry.number));
            let text = format!(
                "{title}\n{} · {}\n{}",
                entry.actor,
                entry.event_type.replace('_', " "),
                local_time(entry.created_millis)
            );
            let row = egui::Button::selectable(self.selected == Some(entry.number), text)
                .min_size(egui::vec2(ui.available_width(), 0.0));
            if ui.add(row).clicked() {
                out.push(Action::Inspect(entry.number));
            }
            if self.selected == Some(entry.number) {
                self.version(ui, palette, entry.number, active, out);
            }
        }
        if !self.pending && self.entries.is_empty() {
            ui.label(
                RichText::new(
                    "No versions match these filters. Clearing filters does not remove history.",
                )
                .color(palette.secondary),
            );
        }
        if self.cursor.is_some()
            && ui
                .add_enabled(!self.pending, egui::Button::new("Load earlier versions"))
                .clicked()
        {
            out.push(Action::Load {
                query: self.query(self.cursor, active),
                reset: false,
            });
        }
    }

    fn version(
        &self,
        ui: &mut Ui,
        palette: &Palette,
        revision: i64,
        active: Option<&SnapshotFile>,
        out: &mut Vec<Action>,
    ) {
        ui.strong(format!("Version {revision}, read-only"));
        if ui
            .add_enabled(
                !self.pending,
                egui::Button::new("Export this source version…"),
            )
            .clicked()
        {
            out.push(Action::Export(revision));
        }
        if let Some(comparison) = &self.comparison {
            let count = comparison.files.len();
            ui.label(format!(
                "{count} changed {} compared with current version {}.",
                if count == 1 { "file" } else { "files" },
                comparison.to
            ));
            for file in &comparison.files {
                let Some(path) = file.after.as_ref().or(file.before.as_ref()) else {
                    continue;
                };
                let change = match (&file.before, &file.after) {
                    (None, _) => "Added".to_owned(),
                    (_, None) => "Deleted".to_owned(),
                    (Some(before), _) if file.renamed => format!("Renamed from {}", before.path),
                    _ if file.content_changed => "Content changed".to_owned(),
                    _ => "Permissions changed".to_owned(),
                };
                ui.label(&path.path);
                ui.label(RichText::new(change).color(palette.secondary));
            }
        }
        let Some(preview) = &self.preview else {
            return;
        };
        ui.strong(&preview.path);
        if let Some(text) = &preview.text
            && !preview.truncated
            && active.is_some_and(|file| file.id == preview.file)
            && ui
                .add_enabled(!self.pending, egui::Button::new("Restore this text"))
                .clicked()
        {
            out.push(Action::Restore {
                file: preview.file.clone(),
                text: text.clone(),
                revision: preview.revision,
            });
        }
        if preview.truncated {
            ui.label(format!(
                "Preview limited to the first 4 MiB of {} bytes. Export this source version for the complete file.",
                preview.size
            ));
        }
        match &preview.text {
            Some(text) => {
                // Only visible lines are laid out, because a version can be megabytes long.
                let lines: Vec<&str> = text.lines().collect();
                let height = ui.text_style_height(&egui::TextStyle::Monospace);
                egui::ScrollArea::both()
                    .id_salt("history-preview")
                    .max_height(320.0)
                    .auto_shrink([false, true])
                    .show_rows(ui, height, lines.len(), |ui, rows| {
                        for line in &lines[rows] {
                            ui.add(egui::Label::new(RichText::new(*line).monospace()).extend());
                        }
                    });
            }
            None => {
                ui.label(format!(
                    "Binary asset, {} bytes. Use the source-version export to recover it.",
                    preview.size
                ));
            }
        }
    }

    /// Clears the previous version before a new one is read.
    pub fn select(&mut self, revision: i64) {
        self.selected = Some(revision);
        self.comparison = None;
        self.preview = None;
    }
}
