use openlatex_history::{EditingSession, ProjectSettings, TimelineQuery};
use std::{fs, io::Read};
use tempfile::tempdir;

fn settings() -> ProjectSettings {
    ProjectSettings {
        root_file: "main.tex".into(),
        engine: "pdflatex".into(),
        runtime: "query-fixture".into(),
    }
}

#[test]
fn naming_a_checkpoint_flushes_pending_text_without_rewriting_older_names() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("main.tex"), "Original").unwrap();
    let session = EditingSession::create(root.path(), &settings(), "Ada").unwrap();
    let id = session.files().unwrap().remove(0).id;
    let accepted = session.edit(&id, 0, 0..8, "Current café").unwrap();
    let first = session.name_checkpoint("Before review").unwrap();
    assert_eq!(
        fs::read_to_string(root.path().join("main.tex")).unwrap(),
        "Current café"
    );
    assert_eq!(session.state().unwrap().durable_revision, accepted);
    let second = session.name_checkpoint("Submission candidate").unwrap();
    assert!(second > first);
    let page = session
        .timeline(TimelineQuery {
            limit: 20,
            cursor: None,
            actor: None,
            event_type: None,
            label: Some("review".into()),
            file_id: None,
        })
        .unwrap();
    assert_eq!(
        page.entries
            .iter()
            .map(|entry| (entry.number, entry.label.as_deref()))
            .collect::<Vec<_>>(),
        vec![(first, Some("Before review"))]
    );
    drop(session);
    let reopened = EditingSession::open(root.path(), "Bob").unwrap();
    assert_eq!(reopened.read_file(&id).unwrap(), "Current café");
    assert_eq!(reopened.state().unwrap().checkpoint, second);
}

#[test]
fn current_source_export_flushes_and_selects_the_new_revision_not_the_previous_checkpoint() {
    let root = tempdir().unwrap();
    let output = tempdir().unwrap();
    fs::write(root.path().join("main.tex"), "Original").unwrap();
    let session = EditingSession::create(root.path(), &settings(), "Ada").unwrap();
    let id = session.files().unwrap().remove(0).id;
    session
        .edit(&id, 0, 0..8, "Current pending source")
        .unwrap();
    let destination = output.path().join("source.zip");
    session.export_source_zip(0, destination.clone()).unwrap();
    let mut archive = zip::ZipArchive::new(fs::File::open(destination).unwrap()).unwrap();
    let mut source = String::new();
    archive
        .by_name("main.tex")
        .unwrap()
        .read_to_string(&mut source)
        .unwrap();
    assert_eq!(source, "Current pending source");
    assert!(session.state().unwrap().is_saved());
}

#[test]
fn failed_named_checkpoint_preserves_accepted_text_and_external_work_separately() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("main.tex"), "Original").unwrap();
    let session = EditingSession::create(root.path(), &settings(), "Ada").unwrap();
    let id = session.files().unwrap().remove(0).id;
    session
        .edit(&id, 0, 0..8, "Pending accepted source")
        .unwrap();
    fs::write(root.path().join("main.tex"), "External work").unwrap();
    assert!(session.name_checkpoint("Must not claim saved").is_err());
    assert_eq!(session.read_file(&id).unwrap(), "Pending accepted source");
    assert_eq!(
        fs::read_to_string(root.path().join("main.tex")).unwrap(),
        "External work"
    );
    let page = session
        .timeline(TimelineQuery {
            limit: 20,
            cursor: None,
            actor: None,
            event_type: None,
            label: Some("Must not claim saved".into()),
            file_id: None,
        })
        .unwrap();
    assert!(page.entries.is_empty());
}
