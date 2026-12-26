use openlatex_history::{History, ProjectSettings};
use std::fs;
use tempfile::tempdir;

fn settings() -> ProjectSettings {
    ProjectSettings {
        root_file: "main.tex".into(),
        engine: "pdflatex".into(),
        runtime: "tree-fixture".into(),
    }
}

#[test]
fn restoring_preserves_empty_directories_and_removes_later_directory_trees() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Root").unwrap();
    fs::create_dir(project.path().join("empty-assets")).unwrap();
    let mut history = History::create(project.path()).unwrap();
    let original = history.capture(&settings(), "Ada", None).unwrap();
    fs::remove_dir(project.path().join("empty-assets")).unwrap();
    fs::create_dir_all(project.path().join("new/nested")).unwrap();
    fs::write(
        project.path().join("new/nested/chapter.tex"),
        b"New chapter",
    )
    .unwrap();
    history.restore(original, "Ada").unwrap();
    assert!(project.path().join("empty-assets").is_dir());
    assert!(!project.path().join("new").exists());
}

#[test]
fn file_directory_transitions_restore_in_both_directions() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Root").unwrap();
    fs::write(project.path().join("chapter"), b"Original file").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let as_file = history.capture(&settings(), "Ada", None).unwrap();
    fs::remove_file(project.path().join("chapter")).unwrap();
    fs::create_dir(project.path().join("chapter")).unwrap();
    fs::write(project.path().join("chapter/intro.tex"), b"Nested chapter").unwrap();
    let as_directory = history.capture(&settings(), "Ada", None).unwrap();
    history.restore(as_file, "Ada").unwrap();
    assert_eq!(
        fs::read(project.path().join("chapter")).unwrap(),
        b"Original file"
    );
    history.restore(as_directory, "Ada").unwrap();
    assert_eq!(
        fs::read(project.path().join("chapter/intro.tex")).unwrap(),
        b"Nested chapter"
    );
}

#[cfg(unix)]
#[test]
fn restoring_an_executable_preserves_its_recorded_permission_bits() {
    use std::os::unix::fs::PermissionsExt;
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Root").unwrap();
    fs::write(project.path().join("build.sh"), b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(
        project.path().join("build.sh"),
        fs::Permissions::from_mode(0o750),
    )
    .unwrap();
    let mut history = History::create(project.path()).unwrap();
    let original = history.capture(&settings(), "Ada", None).unwrap();
    fs::write(project.path().join("build.sh"), b"Changed").unwrap();
    fs::set_permissions(
        project.path().join("build.sh"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    history.restore(original, "Ada").unwrap();
    assert_eq!(
        fs::metadata(project.path().join("build.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o750
    );
}

#[test]
fn case_aliased_history_metadata_cannot_be_captured_as_source() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Root").unwrap();
    let mut history = History::create(project.path()).unwrap();
    history.capture(&settings(), "Ada", None).unwrap();
    drop(history);
    fs::rename(
        project.path().join(".openlatex"),
        project.path().join(".OPENLATEX"),
    )
    .unwrap();
    match History::open(project.path()) {
        Ok(mut reopened) => {
            let number = reopened.capture(&settings(), "Ada", None).unwrap();
            assert!(
                reopened
                    .revision(number)
                    .unwrap()
                    .files
                    .iter()
                    .all(|file| !file.path.to_ascii_lowercase().starts_with(".openlatex/"))
            );
        }
        Err(_) => {
            assert!(project.path().join(".OPENLATEX/manifest.json").is_file());
            assert_eq!(fs::read(project.path().join("main.tex")).unwrap(), b"Root");
        }
    }
}
