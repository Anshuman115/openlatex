use openlatex_history::{EditingSession, FlushReason, History, ProjectSettings};
use std::fs;
use tempfile::tempdir;

fn settings() -> ProjectSettings {
    ProjectSettings {
        root_file: "main.tex".into(),
        engine: "pdflatex".into(),
        runtime: "session-fixture".into(),
    }
}

#[test]
fn explicit_save_reaches_durable_history_and_restores_exact_unicode_and_newlines() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), "A😀B\r\n").unwrap();
    let session = EditingSession::create(project.path(), &settings(), "Ada").unwrap();
    let file_id = session.files().unwrap().remove(0).id;
    let accepted = session.edit(&file_id, 0, 1..3, "café").unwrap();
    let pending = session.state().unwrap();
    assert_eq!(pending.visible_revision, accepted);
    assert_eq!(pending.accepted_revision, accepted);
    assert!(pending.durable_revision <= pending.accepted_revision);
    session.flush(FlushReason::Save).unwrap();
    assert!(session.state().unwrap().is_saved());
    assert_eq!(
        fs::read_to_string(project.path().join("main.tex")).unwrap(),
        "AcaféB\r\n"
    );
    drop(session);
    let reopened = History::open(project.path()).unwrap();
    let latest = reopened.latest_revision().unwrap().unwrap();
    assert_eq!(
        reopened.read_object(&latest.files[0].object).unwrap(),
        "AcaféB\r\n".as_bytes()
    );
}

#[test]
fn invalid_surrogate_offsets_do_not_accept_or_report_unsaved_text_as_saved() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), "A😀B").unwrap();
    let session = EditingSession::create(project.path(), &settings(), "Ada").unwrap();
    let id = session.files().unwrap().remove(0).id;
    assert!(session.edit(&id, 0, 2..3, "X").is_err());
    let rejected = session.state().unwrap();
    assert_eq!(rejected.accepted_revision, 0);
    assert_eq!(rejected.durable_revision, 0);
    assert!(!rejected.is_saved());
    assert_eq!(session.read_file(&id).unwrap(), "A😀B");
    assert!(session.flush(FlushReason::Save).is_err());
    assert_eq!(
        fs::read_to_string(project.path().join("main.tex")).unwrap(),
        "A😀B"
    );
}

#[test]
fn switching_files_flushes_the_pending_file_before_the_new_file_is_used() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), "Main").unwrap();
    fs::write(project.path().join("chapter.tex"), "Chapter").unwrap();
    let session = EditingSession::create(project.path(), &settings(), "Ada").unwrap();
    let files = session.files().unwrap();
    let main = files.iter().find(|file| file.path == "main.tex").unwrap();
    let chapter = files
        .iter()
        .find(|file| file.path == "chapter.tex")
        .unwrap();
    session.select_file(&main.id).unwrap();
    let accepted = session.edit(&main.id, 0, 0..4, "Changed main").unwrap();
    assert_eq!(session.select_file(&chapter.id).unwrap(), "Chapter");
    assert_eq!(session.state().unwrap().durable_revision, accepted);
    assert_eq!(
        fs::read_to_string(project.path().join("main.tex")).unwrap(),
        "Changed main"
    );
}

#[test]
fn an_external_write_makes_close_fail_without_losing_the_accepted_buffer() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), "Original").unwrap();
    let session = EditingSession::create(project.path(), &settings(), "Ada").unwrap();
    let id = session.files().unwrap().remove(0).id;
    session.edit(&id, 0, 0..8, "Accepted new buffer").unwrap();
    fs::write(project.path().join("main.tex"), "External new version").unwrap();
    assert!(session.flush(FlushReason::Close).is_err());
    assert!(!session.state().unwrap().is_saved());
    assert_eq!(session.read_file(&id).unwrap(), "Accepted new buffer");
    assert_eq!(
        fs::read_to_string(project.path().join("main.tex")).unwrap(),
        "External new version"
    );
}

#[test]
fn a_clean_buffer_cannot_claim_saved_after_an_external_change() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), "Original").unwrap();
    let session = EditingSession::create(project.path(), &settings(), "Ada").unwrap();
    let id = session.files().unwrap().remove(0).id;
    assert_eq!(session.read_file(&id).unwrap(), "Original");
    fs::write(project.path().join("main.tex"), "External replacement").unwrap();
    assert!(session.flush(FlushReason::Close).is_err());
    assert!(!session.state().unwrap().is_saved());
    assert_eq!(session.read_file(&id).unwrap(), "Original");
    assert_eq!(
        fs::read_to_string(project.path().join("main.tex")).unwrap(),
        "External replacement"
    );
}

#[test]
fn an_unrelated_outside_change_becomes_its_own_version_and_does_not_block_saving() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), "Original").unwrap();
    fs::write(project.path().join("main.pdf"), "Old build").unwrap();
    let session = EditingSession::create(project.path(), &settings(), "Ada").unwrap();
    let files = session.files().unwrap();
    let id = &files
        .iter()
        .find(|file| file.path == "main.tex")
        .unwrap()
        .id;
    session.edit(id, 0, 0..8, "Edited").unwrap();
    fs::write(project.path().join("main.pdf"), "New build").unwrap();
    fs::write(project.path().join("main.log"), "Log").unwrap();
    assert_eq!(session.flush(FlushReason::Save).unwrap(), 3);
    assert!(session.state().unwrap().is_saved());
    assert_eq!(
        fs::read_to_string(project.path().join("main.tex")).unwrap(),
        "Edited"
    );
    assert_eq!(
        fs::read_to_string(project.path().join("main.pdf")).unwrap(),
        "New build"
    );
    let files = session.files().unwrap();
    assert!(files.iter().any(|file| file.path == "main.log"));
}

#[test]
fn a_stale_edit_requires_display_reconciliation_before_it_can_be_saved() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), "Original").unwrap();
    let session = EditingSession::create(project.path(), &settings(), "Ada").unwrap();
    let id = session.files().unwrap().remove(0).id;
    let accepted = session.edit(&id, 0, 0..8, "Accepted").unwrap();
    assert!(session.edit(&id, 0, 0..8, "Stale replacement").is_err());
    assert_eq!(session.read_file(&id).unwrap(), "Accepted");
    assert_eq!(session.state().unwrap().accepted_revision, accepted);
    assert!(!session.state().unwrap().is_saved());
    assert!(session.flush(FlushReason::Save).is_err());
    session.reconcile_visible(accepted).unwrap();
    session.flush(FlushReason::Save).unwrap();
    assert!(session.state().unwrap().is_saved());
    assert_eq!(
        fs::read_to_string(project.path().join("main.tex")).unwrap(),
        "Accepted"
    );
}
