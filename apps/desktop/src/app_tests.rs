use super::*;
use egui_kittest::{Harness, kittest::Queryable};
use tempfile::TempDir;

pub fn wait(harness: &mut Harness<'_, App>, what: &str, ready: impl Fn(&App) -> bool) {
    let limit = Instant::now() + Duration::from_secs(20);
    while !ready(harness.state()) {
        assert!(
            Instant::now() < limit,
            "{what}: {:?}",
            harness.state().error
        );
        std::thread::sleep(Duration::from_millis(5));
        harness.step();
    }
    harness.run_steps(2);
}

pub fn settled(app: &App) -> bool {
    app.pending == 0 && app.replacing == 0 && app.document.is_some()
}

/// Opens a project through the setup form, as a user would after choosing the folder.
pub fn open(files: &[(&str, &str)]) -> (TempDir, Harness<'static, App>) {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().join("paper");
    fs::create_dir(&root).unwrap();
    for (path, text) in files {
        fs::write(root.join(path), text).unwrap();
    }
    let preferences = folder.path().join("preferences");
    let mut harness = Harness::builder()
        .with_size([1120.0, 760.0])
        // The application adds system fonts at run time; the harness has only the bundled ones.
        .allow_missing_glyphs()
        .build_eframe(|context| App::with_preferences(&context.egui_ctx, Some(preferences)));
    harness.state_mut().inspect(root);
    wait(&mut harness, "setup form", |app| app.setup.is_some());
    harness.state_mut().preferences.author = "Ada".into();
    harness.run_steps(2);
    harness.get_by_label("Enable history and edit").click();
    harness.step();
    wait(&mut harness, "open document", settled);
    (folder, harness)
}

pub fn text(harness: &Harness<'_, App>) -> String {
    let document = harness.state().document.as_ref().unwrap();
    document.editor.text().to_owned()
}

pub fn focus_source(harness: &mut Harness<'_, App>, at: std::ops::Range<usize>) {
    let document = harness.state_mut().document.as_mut().unwrap();
    document.editor.select(at);
    harness.run_steps(3);
}

pub fn type_text(harness: &mut Harness<'_, App>, typed: &str) {
    for c in typed.chars() {
        harness.event(egui::Event::Text(c.to_string()));
        harness.step();
    }
}

/// Opens `source` in the Visual editor with the caret at a source offset.
pub fn open_visual(source: &str, at: usize) -> (TempDir, Harness<'static, App>) {
    let (folder, mut harness) = open(&[("main.tex", source)]);
    harness.state_mut().visual = true;
    harness.run_steps(2);
    let id = egui::Id::unique("visual-document");
    harness.ctx.memory_mut(|memory| memory.request_focus(id));
    visual(&mut harness).place(at);
    harness.run_steps(2);
    (folder, harness)
}

pub fn visual<'a>(harness: &'a mut Harness<'_, App>) -> &'a mut VisualEditor {
    &mut harness.state_mut().document.as_mut().unwrap().visual
}

fn press(harness: &mut Harness<'_, App>, modifiers: egui::Modifiers, key: Key) {
    harness.key_press_modifiers(modifiers, key);
    harness.step();
}

/// The session must hold exactly what is displayed.
fn assert_in_step(harness: &mut Harness<'_, App>, expected: &str) {
    wait(harness, "accepted edits", settled);
    assert_eq!(text(harness), expected);
    let app = harness.state();
    assert!(!app.failed, "{:?}", app.error);
    let id = app.document.as_ref().unwrap().view.file_id.clone();
    let token = &app.project.as_ref().unwrap().token;
    let session = app.workspace.session(token, WINDOW).unwrap();
    assert_eq!(session.read_file(&id).unwrap(), expected);
}

const PLAIN: egui::Modifiers = egui::Modifiers::NONE;

#[test]
fn visual_typing_changes_only_its_own_source_and_escapes_it() {
    let source = "% keep\n\\custom{x}\nHello  \\emph{big} world.\r\n\n\\mystery\n";
    let at = source.find(" world").unwrap() + 6;
    let (_folder, mut harness) = open_visual(source, at);
    type_text(&mut harness, " 50% & {a_b} ");
    type_text(&mut harness, "é😀");
    let expected = source.replace(" world.", " world 50\\% \\& \\{a\\_b\\} é😀.");
    assert_in_step(&mut harness, &expected);
    press(&mut harness, egui::Modifiers::COMMAND, Key::Z);
    wait(&mut harness, "undo", |app| {
        app.notice == "Undone." && settled(app)
    });
    assert_in_step(&mut harness, source);
    // Undo leaves the caret where the text was, so typing continues there.
    type_text(&mut harness, "!");
    assert_in_step(&mut harness, &source.replace(" world.", " world!."));
}

#[test]
fn visual_paragraphs_split_type_and_join() {
    let (_folder, mut harness) = open_visual("One two\n", 3);
    press(&mut harness, PLAIN, Key::Enter);
    assert_in_step(&mut harness, "One\n\ntwo\n");
    press(&mut harness, PLAIN, Key::Backspace);
    assert_in_step(&mut harness, "Onetwo\n");
    visual(&mut harness).place(6);
    harness.run_steps(2);
    press(&mut harness, PLAIN, Key::Enter);
    type_text(&mut harness, "new ");
    type_text(&mut harness, "line");
    assert_in_step(&mut harness, "Onetwo\n\nnew line\n");
    for _ in 0..8 {
        press(&mut harness, PLAIN, Key::Backspace);
    }
    press(&mut harness, PLAIN, Key::Backspace);
    type_text(&mut harness, "!");
    assert_in_step(&mut harness, "Onetwo!\n");
}

#[test]
fn visual_refuses_changes_that_reach_into_protected_source() {
    // Typing a letter straight after a command would rename the command.
    let source = "\\mystery, then\n";
    let (_folder, mut harness) = open_visual(source, 8);
    press(&mut harness, PLAIN, Key::Backspace);
    assert!(visual(&mut harness).issue().is_some());
    press(&mut harness, PLAIN, Key::Backspace);
    type_text(&mut harness, "x");
    assert_in_step(&mut harness, source);

    let source = "a \\mystery\n\nb\n";
    let (_folder, mut harness) = open_visual(source, 10);
    type_text(&mut harness, "x");
    assert!(visual(&mut harness).issue().is_some());
    assert_in_step(&mut harness, source);

    // Joining would pull the next paragraph into the comment.
    let source = "a % note\n\nb\n";
    let (_folder, mut harness) = open_visual(source, 10);
    press(&mut harness, PLAIN, Key::Backspace);
    assert_in_step(&mut harness, source);
}

#[test]
fn visual_formatting_applies_and_comes_off_again() {
    let (_folder, mut harness) = open_visual("One two three\n", 4);
    visual(&mut harness).select_to(7);
    press(&mut harness, egui::Modifiers::COMMAND, Key::B);
    assert_in_step(&mut harness, "One \\textbf{two} three\n");
    visual(&mut harness).place(12);
    harness.run_steps(2);
    visual(&mut harness).select_to(15);
    press(&mut harness, egui::Modifiers::COMMAND, Key::B);
    assert_in_step(&mut harness, "One two three\n");
    // Without a selection nothing changes.
    press(&mut harness, egui::Modifiers::COMMAND, Key::I);
    assert!(visual(&mut harness).issue().is_some());
    assert_in_step(&mut harness, "One two three\n");
}

#[test]
fn visual_selection_across_paragraphs_and_formats_is_replaced_exactly() {
    let source = "Alpha \\emph{beta gamma}.\n\nDelta \\textbf{end}\n";
    let (_folder, mut harness) = open_visual(source, 17);
    let to = source.find("lta").unwrap();
    visual(&mut harness).select_to(to);
    type_text(&mut harness, "X");
    assert_in_step(&mut harness, "Alpha \\emph{beta X}lta \\textbf{end}\n");
}

#[test]
fn visual_table_cells_and_fields_edit_in_place() {
    let source = "\\begin{tabular}{ll}\na & b \\\\\nc & \\\\\n\\end{tabular}\n\nSee \\ref{old}.\n";
    let at = source.find("a &").unwrap() + 1;
    let (_folder, mut harness) = open_visual(source, at);
    type_text(&mut harness, "1");
    press(&mut harness, PLAIN, Key::Enter);
    press(&mut harness, PLAIN, Key::Enter);
    press(&mut harness, PLAIN, Key::Enter);
    type_text(&mut harness, "d");
    press(&mut harness, PLAIN, Key::Enter);
    assert!(visual(&mut harness).issue().is_some());
    let expected = source.replace("a &", "a1 &").replace("c & ", "c &d ");
    assert_in_step(&mut harness, &expected);

    visual(&mut harness).place(expected.find("\\ref").unwrap());
    harness.run_steps(2);
    press(&mut harness, PLAIN, Key::ArrowRight);
    press(&mut harness, PLAIN, Key::Enter);
    harness.run_steps(2);
    harness.get_by_label("Apply").click();
    harness.run_steps(2);
    assert_in_step(&mut harness, &expected);
}

#[test]
fn a_visual_selection_opens_as_the_same_selection_in_source() {
    let source = "Alpha \\emph{beta} see \\ref{old}.\n\nDelta end\n";
    let from = source.find("beta").unwrap();
    let (_folder, mut harness) = open_visual(source, from);
    visual(&mut harness).select_to(source.find(" end").unwrap());
    harness.run_steps(2);
    harness.get_by_label("Edit selection in Source").click();
    harness.run_steps(3);
    assert!(!harness.state().visual);
    type_text(&mut harness, "X");
    assert_in_step(&mut harness, "Alpha \\emph{X end\n");
}

#[test]
fn a_screen_reader_can_read_and_move_the_caret_in_both_editors() {
    use egui::accesskit::{Action, ActionData, ActionRequest, TextPosition, TextSelection, TreeId};
    let (_folder, mut harness) = open_visual("One two three\n", 0);
    let select = |harness: &mut Harness<'_, App>, name: &str, from: usize, to: usize| {
        let id = egui::Id::unique(name);
        let run = id.with(0usize).with(0usize).accesskit_id();
        let position = |character_index| TextPosition {
            node: run,
            character_index,
        };
        harness.event(egui::Event::AccessKitActionRequest(ActionRequest {
            action: Action::SetTextSelection,
            target_tree: TreeId::ROOT,
            target_node: id.accesskit_id(),
            data: Some(ActionData::SetTextSelection(TextSelection {
                anchor: position(from),
                focus: position(to),
            })),
        }));
        harness.run_steps(2);
    };
    let value = |harness: &Harness<'_, App>, label: &str| harness.get_by_label(label).value();
    assert_eq!(value(&harness, "Visual document").unwrap(), "One two three");
    select(&mut harness, "visual-document", 4, 7);
    type_text(&mut harness, "2");
    assert_in_step(&mut harness, "One 2 three\n");
    harness.state_mut().visual = false;
    focus_source(&mut harness, 0..0);
    assert_eq!(value(&harness, "LaTeX source").unwrap(), "One 2 three\n");
    select(&mut harness, "latex-source", 6, 6);
    type_text(&mut harness, "+");
    assert_in_step(&mut harness, "One 2 +three\n");
}

/// Two pages of Helvetica; the first links to the second by name and to a web address.
fn small_pdf() -> Vec<u8> {
    let page = |text: &str| {
        let content = format!("BT /F 20 Tf 50 700 Td [({text}) -400 (after)] TJ ET");
        format!("<</Length {}>>stream\n{content}\nendstream", content.len())
    };
    let objects = [
        "<</Type/Catalog/Pages 2 0 R/Names<</Dests<</Names[(chapter)[4 0 R/XYZ 0 500 null]]>>>>>>"
            .to_owned(),
        "<</Type/Pages/Count 2/Kids[3 0 R 4 0 R]/MediaBox[0 0 600 800]\
            /Resources<</Font<</F<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>>>>>>>"
            .to_owned(),
        "<</Type/Page/Parent 2 0 R/Contents 5 0 R/Annots[\
            <</Subtype/Link/Rect[50 700 100 720]/A<</S/GoTo/D(chapter)>>>>\
            <</Subtype/Link/Rect[50 600 100 620]/A<</S/URI/URI(https://example.org)>>>>]>>"
            .to_owned(),
        "<</Type/Page/Parent 2 0 R/Contents 6 0 R>>".to_owned(),
        page("Alpha"),
        page("Beta"),
    ];
    let mut pdf = String::from("%PDF-1.7\n");
    let mut offsets = String::new();
    for (index, object) in objects.iter().enumerate() {
        offsets += &format!("{:010} 00000 n \n", pdf.len());
        pdf += &format!("{} 0 obj\n{object}\nendobj\n", index + 1);
    }
    let start = pdf.len();
    pdf += &format!("xref\n0 7\n0000000000 65535 f \n{offsets}");
    pdf += &format!("trailer\n<</Size 7/Root 1 0 R>>\nstartxref\n{start}\n%%EOF\n");
    pdf.into_bytes()
}

#[test]
fn a_pdf_opens_with_its_text_links_and_pages() {
    use crate::pdf::{PageImage, Reader, Target, find};
    let ctx = egui::Context::default();
    let reader = Reader::open(small_pdf(), &ctx).unwrap();
    assert_eq!(reader.sizes, [egui::vec2(600.0, 800.0); 2]);
    reader.want(&[1, 0], 1.0, &(0..=1));
    let limit = Instant::now() + Duration::from_secs(20);
    while reader.content(1).is_none() || reader.image(0).is_none() {
        assert!(Instant::now() < limit);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(
        &*reader.image(1).unwrap(),
        PageImage::Ready { .. }
    ));
    let first = reader.content(0).unwrap();
    // The gap between the words is only a distance in the file.
    assert_eq!(first.text.chars.iter().collect::<String>(), "Alpha after");
    let start = first.text.boxes[0];
    assert!((start.left() - 50.0).abs() < 1.0 && start.bottom() > 100.0 && start.top() < 100.0);
    let query: Vec<char> = "ALPHA  A".replace("  ", " ").chars().collect();
    assert_eq!(find(&first.text, &query, 10), vec![0..7; 1]);
    assert_eq!(first.links[0].target, Target::Page(1, Some(300.0)));
    assert_eq!(
        first.links[1].target,
        Target::Web("https://example.org".into())
    );
    assert!(Reader::open(b"not a pdf".to_vec(), &ctx).is_err());
}

#[test]
fn a_rebuilt_project_pdf_is_reloaded_and_a_broken_one_is_reported() {
    let (folder, mut harness) = open(&[("main.tex", "Text\n")]);
    let path = folder.path().join("paper/main.pdf");
    fs::write(&path, small_pdf()).unwrap();
    let save = |harness: &mut Harness<'_, App>| {
        focus_source(harness, 0..0);
        type_text(harness, "x");
        harness.key_press_modifiers(egui::Modifiers::COMMAND, Key::S);
        harness.step();
    };
    let listed = |app: &App| {
        let mut files = app.project.iter().flat_map(|project| &project.info.files);
        files.find(|file| file.path == "main.pdf").cloned()
    };
    save(&mut harness);
    wait(&mut harness, "PDF in the project", |app| {
        listed(app).is_some()
    });
    let file = listed(harness.state()).unwrap();
    harness.state_mut().select_file(file.clone());
    wait(&mut harness, "PDF", |app| app.pdf.is_some());
    harness.get_by_label("Page 1 of 2");
    // The document stays the LaTeX file; a PDF opens beside it.
    assert!(text(&harness).ends_with("Text\n"));

    let mut rebuilt = small_pdf();
    rebuilt.extend_from_slice(b"% rebuilt\n");
    fs::write(&path, rebuilt).unwrap();
    save(&mut harness);
    wait(&mut harness, "reloaded PDF", |app| {
        app.pdf
            .as_ref()
            .is_some_and(|pdf| pdf.object != file.object)
    });
    fs::write(&path, b"%PDF-1.7 broken").unwrap();
    save(&mut harness);
    wait(&mut harness, "error", |app| app.error.is_some());
    assert!(harness.state().error.as_ref().unwrap().contains("main.pdf"));
    assert!(
        harness.state().pdf.is_some(),
        "the last readable PDF stays open"
    );
}

#[test]
fn typing_is_saved_to_the_file_and_undone_in_one_step() {
    let (folder, mut harness) = open(&[("main.tex", "Prix : 5 €\nend\n")]);
    focus_source(&mut harness, 12..12);
    type_text(&mut harness, " net 😀");
    wait(&mut harness, "accepted typing", settled);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, Key::S);
    harness.step();
    wait(&mut harness, "save", |app| {
        app.notice.starts_with("Project saved")
    });
    let saved = fs::read_to_string(folder.path().join("paper/main.tex")).unwrap();
    assert_eq!(saved, "Prix : 5 € net 😀\nend\n");
    harness.key_press_modifiers(egui::Modifiers::COMMAND, Key::Z);
    harness.step();
    wait(&mut harness, "undo", |app| app.notice == "Undone.");
    assert_eq!(text(&harness), "Prix : 5 €\nend\n");
    assert!(harness.state().error.is_none());
}

#[test]
fn several_carets_and_undo_while_typing_keep_the_session_in_step() {
    let (_folder, mut harness) = open(&[("main.tex", "one\ntwo\nthree\n")]);
    focus_source(&mut harness, 0..0);
    let down = egui::Modifiers::COMMAND | egui::Modifiers::ALT;
    harness.key_press_modifiers(down, Key::ArrowDown);
    harness.step();
    type_text(&mut harness, "% ");
    harness.key_press_modifiers(egui::Modifiers::COMMAND, Key::Z);
    harness.step();
    type_text(&mut harness, "ignored while undo is running");
    wait(&mut harness, "undo", |app| {
        app.notice == "Undone." && settled(app)
    });
    let id = harness
        .state()
        .document
        .as_ref()
        .unwrap()
        .view
        .file_id
        .clone();
    let app = harness.state();
    let token = &app.project.as_ref().unwrap().token;
    let session = app.workspace.session(token, WINDOW).unwrap();
    assert_eq!(session.read_file(&id).unwrap(), text(&harness));
    assert!(!app.failed, "{:?}", app.error);
}

#[test]
fn a_rejected_edit_keeps_the_displayed_text_until_the_user_replaces_it() {
    let (_folder, mut harness) = open(&[("main.tex", "Original\n")]);
    let link = Arc::clone(&harness.state().project.as_ref().unwrap().link);
    link.accepted.store(99, Ordering::SeqCst);
    focus_source(&mut harness, 0..0);
    type_text(&mut harness, "X");
    wait(&mut harness, "rejection", |app| app.failed);
    type_text(&mut harness, "Y");
    assert_eq!(text(&harness), "XOriginal\n");
    harness.state_mut().request_close();
    wait(&mut harness, "refused close", |app| !app.closing);
    assert!(!harness.state().closed);
    harness.get_by_label("Reload accepted version…").click();
    harness.run_steps(2);
    harness.get_by_label("Replace displayed text").click();
    harness.step();
    wait(&mut harness, "reload", |app| !app.failed);
    assert_eq!(text(&harness), "Original\n");
    focus_source(&mut harness, 0..0);
    type_text(&mut harness, "Z");
    wait(&mut harness, "edit after reload", settled);
    assert!(!harness.state().failed);
}

#[test]
fn an_earlier_version_is_restored_as_an_undoable_edit() {
    let (folder, mut harness) = open(&[("main.tex", "First\n")]);
    focus_source(&mut harness, 0..5);
    type_text(&mut harness, "Second");
    harness.state_mut().save_then(|_| {});
    wait(&mut harness, "save", |app| {
        app.notice.starts_with("Project saved")
    });
    harness.get_by_label("History").click();
    harness.step();
    wait(&mut harness, "versions", |app| {
        app.history.as_ref().is_some_and(|panel| !panel.pending)
    });
    harness
        .state_mut()
        .history_action(history_panel::Action::Inspect(1));
    wait(&mut harness, "preview", |app| {
        app.history.as_ref().is_some_and(|panel| !panel.pending)
    });
    harness.get_by_label("Restore this text").click();
    harness.step();
    wait(&mut harness, "restore", |app| {
        app.notice.starts_with("Restored")
    });
    let path = folder.path().join("paper/main.tex");
    assert_eq!(fs::read_to_string(&path).unwrap(), "First\n");
    harness.state_mut().undo(false);
    wait(&mut harness, "undo", |app| app.notice == "Undone.");
    assert_eq!(text(&harness), "Second\n");
}

#[test]
fn closing_writes_accepted_work() {
    let (folder, mut harness) = open(&[("main.tex", "Text\n")]);
    focus_source(&mut harness, 4..4);
    type_text(&mut harness, "!");
    harness.state_mut().request_close();
    wait(&mut harness, "close", |app| app.closed);
    let saved = fs::read_to_string(folder.path().join("paper/main.tex")).unwrap();
    assert_eq!(saved, "Text!\n");
}
