use openlatex_history::{EditOrigin, EditingSession, FlushReason, ProjectSettings};
use std::fs;
use tempfile::tempdir;

fn settings() -> ProjectSettings {
    ProjectSettings {
        root_file: "main.tex".into(),
        engine: "pdflatex".into(),
        runtime: "undo-fixture".into(),
    }
}

#[test]
fn page_origin_edit_is_undone_and_redone_by_the_same_session_as_source() {
    let root = tempdir().unwrap();
    fs::write(
        root.path().join("main.tex"),
        "\\section{Old title}\r\nUnchanged \\custom{body}.\r\n",
    )
    .unwrap();
    let session = EditingSession::create(root.path(), &settings(), "Ada").unwrap();
    let id = session.files().unwrap().remove(0).id;
    let accepted = session
        .edit_grouped(
            &id,
            0,
            9..18,
            "New 20\\% \\& title",
            "page:window1:1",
            EditOrigin::Page,
        )
        .unwrap();
    assert_eq!(
        session.read_file(&id).unwrap(),
        "\\section{New 20\\% \\& title}\r\nUnchanged \\custom{body}.\r\n"
    );
    session.select_file(&id).unwrap();
    let undone = session.undo(accepted).unwrap();
    assert_eq!(
        session.read_file(&id).unwrap(),
        "\\section{Old title}\r\nUnchanged \\custom{body}.\r\n"
    );
    let redone = session.redo(undone).unwrap();
    assert_eq!(
        session.read_file(&id).unwrap(),
        "\\section{New 20\\% \\& title}\r\nUnchanged \\custom{body}.\r\n"
    );
    session.flush(FlushReason::Save).unwrap();
    assert_eq!(session.state().unwrap().durable_revision, redone);
    assert_eq!(
        fs::read_to_string(root.path().join("main.tex")).unwrap(),
        session.read_file(&id).unwrap()
    );
}

#[test]
fn grouped_typing_and_multifile_changes_have_one_inverse_action() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("main.tex"), "A😀\r\n").unwrap();
    fs::write(root.path().join("chapter.tex"), "Chapter").unwrap();
    let session = EditingSession::create(root.path(), &settings(), "Ada").unwrap();
    let files = session.files().unwrap();
    let main = &files
        .iter()
        .find(|file| file.path == "main.tex")
        .unwrap()
        .id;
    let chapter = &files
        .iter()
        .find(|file| file.path == "chapter.tex")
        .unwrap()
        .id;
    let first = session
        .edit_grouped(
            main,
            0,
            0..1,
            "Alpha",
            "window:replace:1",
            EditOrigin::Source,
        )
        .unwrap();
    let second = session
        .edit_grouped(
            main,
            first,
            5..7,
            " café",
            "window:replace:1",
            EditOrigin::Source,
        )
        .unwrap();
    let third = session
        .edit_grouped(
            chapter,
            second,
            0..7,
            "Chapter changed",
            "window:replace:1",
            EditOrigin::Source,
        )
        .unwrap();
    let undone = session.undo(third).unwrap();
    assert_eq!(session.read_file(main).unwrap(), "A😀\r\n");
    assert_eq!(session.read_file(chapter).unwrap(), "Chapter");
    session.redo(undone).unwrap();
    assert_eq!(session.read_file(main).unwrap(), "Alpha café\r\n");
    assert_eq!(session.read_file(chapter).unwrap(), "Chapter changed");
}

#[test]
fn a_stale_visual_edit_cannot_mutate_a_new_file_state() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("main.tex"), "\\section{Title}").unwrap();
    let session = EditingSession::create(root.path(), &settings(), "Ada").unwrap();
    let id = session.files().unwrap().remove(0).id;
    let accepted = session.edit(&id, 0, 0..0, "Prefix ").unwrap();
    assert!(
        session
            .edit_grouped(&id, 0, 9..14, "Wrong span", "visual:1", EditOrigin::Visual)
            .is_err()
    );
    assert_eq!(session.read_file(&id).unwrap(), "Prefix \\section{Title}");
    session.reconcile_visible(accepted).unwrap();
    assert!(session.undo(0).is_err());
    assert_eq!(session.read_file(&id).unwrap(), "Prefix \\section{Title}");
}

#[test]
fn a_new_source_edit_after_undo_discards_only_the_redo_branch() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("main.tex"), "Original").unwrap();
    let session = EditingSession::create(root.path(), &settings(), "Ada").unwrap();
    let id = session.files().unwrap().remove(0).id;
    let first = session.edit(&id, 0, 0..8, "First").unwrap();
    let second = session.edit(&id, first, 0..5, "Second").unwrap();
    let undone = session.undo(second).unwrap();
    assert_eq!(session.read_file(&id).unwrap(), "First");
    let branch = session.edit(&id, undone, 0..5, "Branch").unwrap();
    assert!(session.redo(branch).is_err());
    assert_eq!(session.read_file(&id).unwrap(), "Branch");
    session.reconcile_visible(branch).unwrap();
    session.undo(branch).unwrap();
    assert_eq!(session.read_file(&id).unwrap(), "First");
}
