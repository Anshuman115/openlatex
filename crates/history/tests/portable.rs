use openlatex_history::{History, ProjectSettings};
use std::{fs, path::Path};
use tempfile::tempdir;

fn settings() -> ProjectSettings {
    ProjectSettings {
        root_file: "main.tex".into(),
        engine: "pdflatex".into(),
        runtime: "fixture-runtime-2026".into(),
    }
}

fn copy_folder(source: &Path, destination: &Path) {
    fs::create_dir(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_folder(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn closed_folder_copy_preserves_revisions_authors_settings_and_asset_bytes() {
    let original = tempdir().unwrap();
    let source = b"\\documentclass{article}\r\n% Keep bytes\r\n";
    let asset = b"\0\x89original binary asset\xff";
    fs::write(original.path().join("main.tex"), source).unwrap();
    fs::write(original.path().join("figure.bin"), asset).unwrap();
    let mut history = History::create(original.path()).unwrap();
    let project_id = history.project_id().to_owned();
    let first = history
        .capture(&settings(), "Ada", Some("Before revision"))
        .unwrap();
    fs::write(original.path().join("main.tex"), b"Changed source\n").unwrap();
    fs::write(original.path().join("figure.bin"), b"Replacement").unwrap();
    let second = history.capture(&settings(), "Grace", None).unwrap();
    drop(history);

    let clean_install = tempdir().unwrap();
    let relocated = clean_install.path().join("different-name");
    copy_folder(original.path(), &relocated);
    let reopened = History::open(&relocated).unwrap();
    assert_eq!(reopened.project_id(), project_id);
    let old = reopened.revision(first).unwrap();
    let latest = reopened.revision(second).unwrap();
    assert_eq!(old.actor, "Ada");
    assert_eq!(old.label.as_deref(), Some("Before revision"));
    assert_eq!(latest.actor, "Grace");
    assert_eq!(old.settings, settings());
    let old_source = old
        .files
        .iter()
        .find(|file| file.path == "main.tex")
        .unwrap();
    let new_source = latest
        .files
        .iter()
        .find(|file| file.path == "main.tex")
        .unwrap();
    assert_eq!(old_source.id, new_source.id);
    assert_eq!(reopened.read_object(&old_source.object).unwrap(), source);
    let old_asset = old
        .files
        .iter()
        .find(|file| file.path == "figure.bin")
        .unwrap();
    assert_eq!(reopened.read_object(&old_asset.object).unwrap(), asset);
    assert_eq!(
        fs::read(relocated.join("main.tex")).unwrap(),
        b"Changed source\n"
    );
}

#[test]
fn unknown_metadata_is_rejected_without_reinitializing_or_touching_source() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join(".openlatex")).unwrap();
    let metadata = br#"{"formatVersion":999,"projectId":"future-project"}"#;
    fs::write(project.path().join(".openlatex/manifest.json"), metadata).unwrap();
    fs::write(project.path().join("main.tex"), b"Recoverable source").unwrap();
    assert!(History::open(project.path()).is_err());
    assert!(History::create(project.path()).is_err());
    assert_eq!(
        fs::read(project.path().join(".openlatex/manifest.json")).unwrap(),
        metadata
    );
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Recoverable source"
    );
}

#[test]
fn corrupt_referenced_object_is_not_returned_as_historical_content() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Original").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let revision = history.capture(&settings(), "Ada", None).unwrap();
    let file = history.revision(revision).unwrap().files.remove(0);
    fs::write(
        project.path().join(".openlatex/objects").join(&file.object),
        b"Corrupt",
    )
    .unwrap();
    assert!(history.read_object(&file.object).is_err());
}

#[cfg(unix)]
#[test]
fn a_source_symlink_cannot_import_outside_content_into_portable_history() {
    let project = tempdir().unwrap();
    let outside = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Document").unwrap();
    fs::write(outside.path().join("private.tex"), b"Private").unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("private.tex"),
        project.path().join("escape.tex"),
    )
    .unwrap();
    let mut history = History::create(project.path()).unwrap();
    assert!(history.capture(&settings(), "Ada", None).is_err());
    assert_eq!(
        fs::read(outside.path().join("private.tex")).unwrap(),
        b"Private"
    );
}
