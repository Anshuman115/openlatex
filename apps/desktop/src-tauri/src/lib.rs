mod workspace;

use openlatex_history::{
    DocumentView, EditOrigin, EditingSession, FlushReason, FormatEdit, HistoricalPreview,
    NodeBatch, NodeEdit, ProjectSettings, RevisionComparison, SaveState, SessionInfo, TimelinePage,
    TimelineQuery,
};
use openlatex_project::inspect_project;
use serde::{Deserialize, Serialize};
use std::{io, sync::Arc};
use tauri::{AppHandle, Emitter, State, Window};
use tauri_plugin_dialog::DialogExt;
use workspace::{SelectedProject, Workspace};

async fn work<T: Send + 'static>(
    action: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(action)
        .await
        .map_err(|error| format!("The project operation stopped unexpectedly: {error}"))?
        .map_err(|error| error.to_string())
}

fn session(
    workspace: &Workspace,
    window: &Window,
    token: &str,
) -> Result<Arc<EditingSession>, String> {
    workspace
        .session(token, window.label())
        .map_err(|error| error.to_string())
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionChanged {
    token: String,
    state: SaveState,
}

fn broadcast(app: &AppHandle, workspace: &Workspace, session: &Arc<EditingSession>) {
    if let (Ok(state), Ok(subscribers)) = (session.state(), workspace.subscribers(session)) {
        for (window, token) in subscribers {
            let _ = app.emit_to(
                window,
                "session-changed",
                SessionChanged {
                    token,
                    state: state.clone(),
                },
            );
        }
    }
}

#[tauri::command]
async fn choose_project(
    app: AppHandle,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<Option<SelectedProject>, String> {
    let workspace = Arc::clone(&workspace);
    let label = window.label().to_owned();
    work(move || {
        let Some(folder) = app.dialog().file().blocking_pick_folder() else {
            return Ok(None);
        };
        let root = folder.into_path().map_err(|error| {
            io::Error::other(format!("The chosen folder is not local: {error}"))
        })?;
        workspace
            .register(inspect_project(&root)?, &label)
            .map(Some)
    })
    .await
}

#[tauri::command]
async fn activate_project(
    token: String,
    settings: ProjectSettings,
    actor: String,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<SessionInfo, String> {
    let workspace = Arc::clone(&workspace);
    let label = window.label().to_owned();
    work(move || workspace.activate(&token, &label, settings, &actor)).await
}

#[tauri::command]
async fn read_document(
    token: String,
    file_id: String,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<DocumentView, String> {
    let session = session(&workspace, &window, &token)?;
    work(move || {
        session
            .select_file(&file_id)
            .and_then(|_| session.document(&file_id))
    })
    .await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SourceEdit {
    file_id: String,
    expected_revision: u64,
    from: usize,
    to: usize,
    replacement: String,
    group: String,
}

#[tauri::command]
async fn source_edit(
    token: String,
    edit: SourceEdit,
    app: AppHandle,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<SaveState, String> {
    let session = session(&workspace, &window, &token)?;
    let workspace = Arc::clone(&workspace);
    work(move || {
        session.edit_grouped(
            &edit.file_id,
            edit.expected_revision,
            edit.from..edit.to,
            &edit.replacement,
            &edit.group,
            EditOrigin::Source,
        )?;
        let state = session.state()?;
        broadcast(&app, &workspace, &session);
        Ok(state)
    })
    .await
}

#[tauri::command]
async fn node_edit(
    token: String,
    edit: NodeEdit,
    app: AppHandle,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<DocumentView, String> {
    let session = session(&workspace, &window, &token)?;
    let workspace = Arc::clone(&workspace);
    work(move || {
        let id = edit.file_id.clone();
        session.edit_node(edit)?;
        let document = session.document(&id)?;
        broadcast(&app, &workspace, &session);
        Ok(document)
    })
    .await
}

#[tauri::command]
async fn nodes_edit(
    token: String,
    edit: NodeBatch,
    app: AppHandle,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<DocumentView, String> {
    let session = session(&workspace, &window, &token)?;
    let workspace = Arc::clone(&workspace);
    work(move || {
        let id = edit.file_id.clone();
        session.edit_nodes(edit)?;
        let document = session.document(&id)?;
        broadcast(&app, &workspace, &session);
        Ok(document)
    })
    .await
}

#[tauri::command]
async fn format_visual(
    token: String,
    edit: FormatEdit,
    app: AppHandle,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<DocumentView, String> {
    let session = session(&workspace, &window, &token)?;
    let workspace = Arc::clone(&workspace);
    work(move || {
        let id = edit.file_id.clone();
        session.format_visual(edit)?;
        let document = session.document(&id)?;
        broadcast(&app, &workspace, &session);
        Ok(document)
    })
    .await
}

#[tauri::command]
async fn edit_history(
    token: String,
    file_id: String,
    expected_revision: u64,
    redo: bool,
    app: AppHandle,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<DocumentView, String> {
    let session = session(&workspace, &window, &token)?;
    let workspace = Arc::clone(&workspace);
    work(move || {
        if redo {
            session.redo(expected_revision)?;
        } else {
            session.undo(expected_revision)?;
        }
        let document = session.document(&file_id)?;
        broadcast(&app, &workspace, &session);
        Ok(document)
    })
    .await
}

#[tauri::command]
async fn save_project(
    token: String,
    app: AppHandle,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<SaveState, String> {
    let session = session(&workspace, &window, &token)?;
    let workspace = Arc::clone(&workspace);
    work(move || {
        session.flush(FlushReason::Save)?;
        let state = session.state()?;
        broadcast(&app, &workspace, &session);
        Ok(state)
    })
    .await
}

#[tauri::command]
async fn session_state(
    token: String,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<SaveState, String> {
    let session = session(&workspace, &window, &token)?;
    work(move || session.state()).await
}

#[tauri::command]
async fn reconcile_document(
    token: String,
    file_id: String,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<DocumentView, String> {
    let session = session(&workspace, &window, &token)?;
    work(move || {
        let document = session.document(&file_id)?;
        session.reconcile_visible(document.projection.revision)?;
        session.document(&file_id)
    })
    .await
}

#[tauri::command]
async fn close_project(
    token: String,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<(), String> {
    let workspace = Arc::clone(&workspace);
    let label = window.label().to_owned();
    work(move || workspace.close(&token, &label)).await
}

#[tauri::command]
async fn history_timeline(
    token: String,
    query: TimelineQuery,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<TimelinePage, String> {
    let session = session(&workspace, &window, &token)?;
    work(move || session.timeline(query)).await
}

#[tauri::command]
async fn historical_preview(
    token: String,
    revision: i64,
    file_id: String,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<HistoricalPreview, String> {
    let session = session(&workspace, &window, &token)?;
    work(move || session.historical_preview(revision, &file_id)).await
}

#[tauri::command]
async fn compare_revisions(
    token: String,
    from: i64,
    to: i64,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<RevisionComparison, String> {
    let session = session(&workspace, &window, &token)?;
    work(move || session.compare_revisions(from, to)).await
}

#[tauri::command]
async fn document_snapshot(
    token: String,
    file_id: String,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<DocumentView, String> {
    let session = session(&workspace, &window, &token)?;
    work(move || session.document(&file_id)).await
}

#[tauri::command]
async fn project_info(
    token: String,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<SessionInfo, String> {
    let session = session(&workspace, &window, &token)?;
    work(move || session.info()).await
}

#[tauri::command]
async fn name_checkpoint(
    token: String,
    label: String,
    app: AppHandle,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<SaveState, String> {
    let session = session(&workspace, &window, &token)?;
    let workspace = Arc::clone(&workspace);
    work(move || {
        session.name_checkpoint(&label)?;
        let state = session.state()?;
        broadcast(&app, &workspace, &session);
        Ok(state)
    })
    .await
}

#[tauri::command]
async fn export_source(
    token: String,
    revision: i64,
    app: AppHandle,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<Option<String>, String> {
    let session = session(&workspace, &window, &token)?;
    work(move || {
        let Some(destination) = app
            .dialog()
            .file()
            .set_file_name("source.zip")
            .add_filter("Source ZIP", &["zip"])
            .blocking_save_file()
        else {
            return Ok(None);
        };
        let destination = destination.into_path().map_err(io::Error::other)?;
        session.export_source_zip(revision, destination.clone())?;
        Ok(Some(destination.display().to_string()))
    })
    .await
}

#[tauri::command]
async fn read_project_pdf(
    token: String,
    file_id: String,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<tauri::ipc::Response, String> {
    let session = session(&workspace, &window, &token)?;
    work(move || session.read_pdf(&file_id))
        .await
        .map(tauri::ipc::Response::new)
}

#[tauri::command]
async fn save_pdf_copy(
    token: String,
    file_id: String,
    app: AppHandle,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<Option<String>, String> {
    let session = session(&workspace, &window, &token)?;
    work(move || {
        let bytes = session.read_pdf(&file_id)?;
        let name = session
            .files()?
            .into_iter()
            .find(|file| file.id == file_id)
            .and_then(|file| file.path.rsplit('/').next().map(str::to_owned))
            .unwrap_or_else(|| "document.pdf".to_owned());
        let Some(destination) = app
            .dialog()
            .file()
            .set_file_name(name)
            .add_filter("PDF", &["pdf"])
            .blocking_save_file()
        else {
            return Ok(None);
        };
        let destination = destination.into_path().map_err(io::Error::other)?;
        std::fs::write(&destination, bytes)?;
        Ok(Some(destination.display().to_string()))
    })
    .await
}

#[tauri::command]
async fn finish_close(
    token: Option<String>,
    window: Window,
    workspace: State<'_, Arc<Workspace>>,
) -> Result<(), String> {
    let workspace = Arc::clone(&workspace);
    let label = window.label().to_owned();
    work(move || {
        if let Some(token) = token {
            workspace.close(&token, &label)?;
        }
        Ok(())
    })
    .await?;
    window.destroy().map_err(|error| error.to_string())
}

pub fn run() -> tauri::Result<()> {
    tauri::Builder::default()
        .manage(Arc::new(Workspace::default()))
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            choose_project,
            activate_project,
            read_document,
            document_snapshot,
            project_info,
            source_edit,
            node_edit,
            nodes_edit,
            format_visual,
            edit_history,
            save_project,
            session_state,
            reconcile_document,
            close_project,
            history_timeline,
            historical_preview,
            compare_revisions,
            name_checkpoint,
            export_source,
            read_project_pdf,
            save_pdf_copy,
            finish_close
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.emit("close-requested", ());
            }
        })
        .run(tauri::generate_context!())
}
