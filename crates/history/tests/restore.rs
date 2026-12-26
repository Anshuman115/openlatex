use openlatex_history::{History, ProjectSettings};
use std::fs;
use tempfile::tempdir;

fn settings() -> ProjectSettings {
    ProjectSettings {
        root_file: "main.tex".into(),
        engine: "pdflatex".into(),
        runtime: "fixture-2026".into(),
    }
}

#[test]
fn restoring_creates_a_new_revision_and_preserves_uncheckpointed_current_files() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("main.tex"), b"Original root\r\n").unwrap();
    fs::write(
        project.path().join("chapters/intro.tex"),
        b"Original chapter",
    )
    .unwrap();
    let mut history = History::create(project.path()).unwrap();
    let original = history.capture(&settings(), "Ada", None).unwrap();
    fs::write(project.path().join("main.tex"), b"Pending root").unwrap();
    fs::remove_file(project.path().join("chapters/intro.tex")).unwrap();
    fs::write(project.path().join("new.bin"), b"\0pending asset\xff").unwrap();
    let restored = history.restore(original, "Grace").unwrap();
    assert!(restored > original);
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Original root\r\n"
    );
    assert_eq!(
        fs::read(project.path().join("chapters/intro.tex")).unwrap(),
        b"Original chapter"
    );
    assert!(!project.path().join("new.bin").exists());
    let preserved = history.revision(restored - 1).unwrap();
    let pending_root = preserved
        .files
        .iter()
        .find(|file| file.path == "main.tex")
        .unwrap();
    let pending_asset = preserved
        .files
        .iter()
        .find(|file| file.path == "new.bin")
        .unwrap();
    assert_eq!(
        history.read_object(&pending_root.object).unwrap(),
        b"Pending root"
    );
    assert_eq!(
        history.read_object(&pending_asset.object).unwrap(),
        b"\0pending asset\xff"
    );
    let restored_revision = history.revision(restored).unwrap();
    assert_eq!(restored_revision.actor, "Grace");
    assert_eq!(restored_revision.settings, settings());
    drop(history);
    let reopened = History::open(project.path()).unwrap();
    assert_eq!(
        reopened.revision(original).unwrap().files[0].id,
        restored_revision.files[0].id
    );
}

#[test]
fn deleting_the_root_document_does_not_prevent_preserving_and_restoring_it() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Recoverable root").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let original = history.capture(&settings(), "Ada", None).unwrap();
    fs::remove_file(project.path().join("main.tex")).unwrap();
    history.restore(original, "Ada").unwrap();
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Recoverable root"
    );
}

#[test]
fn corrupt_restore_objects_cannot_replace_current_work() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Old root").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let original = history.capture(&settings(), "Ada", None).unwrap();
    let object = history.revision(original).unwrap().files[0].object.clone();
    fs::write(
        project.path().join(".openlatex/objects").join(object),
        b"Corrupt",
    )
    .unwrap();
    fs::write(project.path().join("main.tex"), b"Current work").unwrap();
    assert!(history.restore(original, "Ada").is_err());
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Current work"
    );
}
