mod app;
mod buffer;
mod completions;
mod history_panel;
mod jobs;
mod pdf;
mod pdf_viewer;
mod source_editor;
mod theme;
mod visual_editor;
mod visual_model;
mod workspace;

use eframe::egui;

fn main() -> eframe::Result {
    #[allow(unused_mut)]
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("OpenLaTeX")
            .with_app_id("in.openlatex.desktop")
            // An empty icon keeps the one in the app bundle instead of egui's.
            .with_icon(egui::IconData::default())
            .with_inner_size([1120.0, 760.0])
            .with_min_inner_size([760.0, 560.0]),
        ..Default::default()
    };
    // The default menu's Quit item ends the process at once. Without it, Command Q reaches the
    // application as a close request, which keeps the window open when saving fails.
    #[cfg(target_os = "macos")]
    {
        options.event_loop_builder = Some(Box::new(|builder| {
            use winit::platform::macos::EventLoopBuilderExtMacOS;
            builder.with_default_menu(false);
        }));
    }
    eframe::run_native(
        "OpenLaTeX",
        options,
        Box::new(|context| Ok(Box::new(app::App::new(&context.egui_ctx)))),
    )
}
