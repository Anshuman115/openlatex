use openlatex_history::{FlushReason, History, ProjectSettings, SessionRegistry};
use std::{fs, path::Path, sync::Arc};
use tempfile::tempdir;

fn initialize(root: &Path) {
    fs::write(root.join("main.tex"), b"Original").unwrap();
    let mut history = History::create(root).unwrap();
    history
        .capture(
            &ProjectSettings {
                root_file: "main.tex".into(),
                engine: "pdflatex".into(),
                runtime: "coordination-fixture".into(),
            },
            "Ada",
            Some("Original"),
        )
        .unwrap();
}

fn copy_folder(source: &Path, destination: &Path) {
    fs::create_dir(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            copy_folder(&entry.path(), &destination.join(entry.file_name()));
        } else {
            fs::copy(entry.path(), destination.join(entry.file_name())).unwrap();
        }
    }
}

#[test]
fn windows_for_the_same_canonical_root_share_accepted_text_and_save_state() {
    let project = tempdir().unwrap();
    initialize(project.path());
    let registry = SessionRegistry::default();
    let first = registry.open(project.path(), "Ada").unwrap();
    let second = registry.open(&project.path().join("."), "Grace").unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    let id = first.files().unwrap().remove(0).id;
    first.edit(&id, 0, 0..8, "Shared accepted text").unwrap();
    assert_eq!(second.read_file(&id).unwrap(), "Shared accepted text");
    second.flush(FlushReason::Save).unwrap();
    assert!(first.state().unwrap().is_saved());
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Shared accepted text"
    );
}

#[test]
fn raw_copies_with_the_same_project_id_have_independent_root_sessions() {
    let parent = tempdir().unwrap();
    let original = parent.path().join("original");
    fs::create_dir(&original).unwrap();
    initialize(&original);
    let copy = parent.path().join("raw-copy");
    copy_folder(&original, &copy);
    let registry = SessionRegistry::default();
    let first = registry.open(&original, "Ada").unwrap();
    let second = registry.open(&copy, "Ada").unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    let id = first.files().unwrap().remove(0).id;
    first.edit(&id, 0, 0..8, "Original-only change").unwrap();
    first.flush(FlushReason::Save).unwrap();
    assert_eq!(second.read_file(&id).unwrap(), "Original");
    assert_eq!(fs::read(copy.join("main.tex")).unwrap(), b"Original");
}

#[test]
fn independent_copy_flushes_pending_work_preserves_history_and_records_origin() {
    let parent = tempdir().unwrap();
    let source = parent.path().join("source");
    fs::create_dir(&source).unwrap();
    initialize(&source);
    let old_id = { History::open(&source).unwrap().project_id().to_owned() };
    let registry = SessionRegistry::default();
    let session = registry.open(&source, "Ada").unwrap();
    let id = session.files().unwrap().remove(0).id;
    session.edit(&id, 0, 0..8, "Pending copied work").unwrap();
    let destination = parent.path().join("independent");
    let new_id = session.copy_to(&destination).unwrap();
    assert_ne!(new_id, old_id);
    assert!(session.state().unwrap().is_saved());
    let copy = History::open(&destination).unwrap();
    assert_eq!(copy.project_id(), new_id);
    assert_eq!(
        fs::read(destination.join("main.tex")).unwrap(),
        b"Pending copied work"
    );
    let oldest = copy.revision(1).unwrap();
    assert_eq!(oldest.label.as_deref(), Some("Original"));
    assert_eq!(oldest.actor, "Ada");
    assert_eq!(
        copy.read_object(&oldest.files[0].object).unwrap(),
        b"Original"
    );
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(destination.join(".openlatex/manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["origin"]["projectId"], old_id);
    assert_eq!(
        manifest["origin"]["revision"],
        copy.latest_revision().unwrap().unwrap().number
    );
}

#[test]
fn independent_copy_never_replaces_an_existing_destination() {
    let parent = tempdir().unwrap();
    let source = parent.path().join("source");
    let destination = parent.path().join("existing");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("keep.txt"), b"Unrelated").unwrap();
    initialize(&source);
    let mut history = History::open(&source).unwrap();
    assert!(history.copy_project(&destination).is_err());
    assert_eq!(
        fs::read(destination.join("keep.txt")).unwrap(),
        b"Unrelated"
    );
    assert!(!destination.join(".openlatex").exists());
}
