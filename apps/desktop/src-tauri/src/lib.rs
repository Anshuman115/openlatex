use openlatex_project::{ProjectSummary, inspect_project};
use tauri::AppHandle;
use tauri_plugin_dialog::DialogExt;

// The native panel is dispatched to the main thread; its caller must wait off that thread.
#[tauri::command]
async fn choose_project(app: AppHandle) -> Result<Option<ProjectSummary>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let Some(folder) = app.dialog().file().blocking_pick_folder() else {
            return Ok(None);
        };
        let root = folder
            .into_path()
            .map_err(|error| format!("The chosen folder is not a local folder: {error}"))?;
        inspect_project(&root)
            .map(Some)
            .map_err(|error| format!("Could not open the folder at {}: {error}", root.display()))
    })
    .await
    .map_err(|error| format!("The folder picker stopped unexpectedly: {error}"))?
}

pub fn run() -> tauri::Result<()> {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![choose_project])
        .run(tauri::generate_context!())
}
