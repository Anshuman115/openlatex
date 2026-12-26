use openlatex_history::{CheckpointFile, FlushReason, History, ProjectSettings};
use std::fs;
use tempfile::tempdir;

fn settings() -> ProjectSettings {
    ProjectSettings {
        root_file: "main.tex".into(),
        engine: "pdflatex".into(),
        runtime: "checkpoint-fixture".into(),
    }
}

#[test]
fn checkpoint_publishes_accepted_bytes_without_first_overwriting_the_working_file() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Original\r\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let file = history.revision(base).unwrap().files.remove(0);
    let saved = history
        .checkpoint_files(
            base,
            &[CheckpointFile {
                file_id: &file.id,
                contents: b"Accepted new text\r\n",
            }],
            "Ada",
            FlushReason::Save,
        )
        .unwrap();
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Accepted new text\r\n"
    );
    let old = history.revision(base).unwrap();
    assert_eq!(
        history.read_object(&old.files[0].object).unwrap(),
        b"Original\r\n"
    );
    drop(history);
    let reopened = History::open(project.path()).unwrap();
    let current = reopened.revision(saved).unwrap();
    assert_eq!(
        reopened.read_object(&current.files[0].object).unwrap(),
        b"Accepted new text\r\n"
    );
}

#[test]
fn checkpoint_refuses_external_work_and_preserves_both_accepted_and_on_disk_versions() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Original").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let file = history.revision(base).unwrap().files.remove(0);
    fs::write(project.path().join("main.tex"), b"External version").unwrap();
    assert!(
        history
            .checkpoint_files(
                base,
                &[CheckpointFile {
                    file_id: &file.id,
                    contents: b"Accepted buffer version"
                }],
                "Ada",
                FlushReason::Automatic
            )
            .is_err()
    );
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"External version"
    );
    assert_eq!(history.read_object(&file.object).unwrap(), b"Original");
    assert_eq!(history.latest_revision().unwrap().unwrap().number, base);
}

#[test]
fn a_stale_checkpoint_cannot_replace_a_newer_durable_edit() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Original").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let file = history.revision(base).unwrap().files.remove(0);
    history
        .checkpoint_files(
            base,
            &[CheckpointFile {
                file_id: &file.id,
                contents: b"Newer durable work",
            }],
            "Ada",
            FlushReason::Save,
        )
        .unwrap();
    assert!(
        history
            .checkpoint_files(
                base,
                &[CheckpointFile {
                    file_id: &file.id,
                    contents: b"Stale work"
                }],
                "Ada",
                FlushReason::Close
            )
            .is_err()
    );
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Newer durable work"
    );
}

#[test]
fn an_identical_save_cannot_acknowledge_a_missing_or_corrupt_history_object() {
    for damage in ["missing", "corrupt"] {
        let project = tempdir().unwrap();
        fs::write(project.path().join("main.tex"), b"Original").unwrap();
        let mut history = History::create(project.path()).unwrap();
        let base = history.capture(&settings(), "Ada", None).unwrap();
        let file = history.revision(base).unwrap().files.remove(0);
        let object = project.path().join(".openlatex/objects").join(&file.object);
        if damage == "missing" {
            fs::remove_file(&object).unwrap();
        } else {
            fs::write(&object, b"Corrupt").unwrap();
        }
        assert!(
            history
                .checkpoint_files(base, &[], "Ada", FlushReason::Save)
                .is_err(),
            "an unchanged save hid {damage} historical content"
        );
        assert_eq!(
            fs::read(project.path().join("main.tex")).unwrap(),
            b"Original"
        );
    }
}
