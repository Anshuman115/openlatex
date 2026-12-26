#![cfg(unix)]

use openlatex_history::{History, ProjectSettings};
use std::{fs, os::unix::fs::PermissionsExt};
use tempfile::tempdir;

#[test]
fn restoring_a_readonly_directory_updates_its_files_before_final_permissions() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Root").unwrap();
    let directory = project.path().join("chapters");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("intro.tex"), b"Original").unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).unwrap();
    let mut history = History::create(project.path()).unwrap();
    let settings = ProjectSettings {
        root_file: "main.tex".into(),
        engine: "pdflatex".into(),
        runtime: "readonly-fixture".into(),
    };
    let original = history.capture(&settings, "Ada", None).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(directory.join("intro.tex"), b"Changed").unwrap();
    let result = history.restore(original, "Ada");
    let contents = fs::read(directory.join("intro.tex")).unwrap();
    let mode = fs::metadata(&directory).unwrap().permissions().mode() & 0o777;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    result.unwrap();
    assert_eq!(contents, b"Original");
    assert_eq!(mode, 0o555);
}
