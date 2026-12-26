use openlatex_history::{History, ProjectSettings, restore_backup_zip};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Permissions},
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};
use tempfile::tempdir;
use zip::{CompressionMethod, DateTime, System, ZipArchive, ZipWriter, write::SimpleFileOptions};

const DESCRIPTOR: &str = ".openlatex-backup.json";

fn settings() -> ProjectSettings {
    ProjectSettings {
        root_file: "main.tex".into(),
        engine: "pdflatex".into(),
        runtime: "backup-fixture-2026".into(),
    }
}

fn digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn names(archive: &mut ZipArchive<File>) -> Vec<String> {
    (0..archive.len())
        .map(|index| {
            archive
                .by_index(index)
                .unwrap()
                .name()
                .unwrap()
                .into_owned()
        })
        .collect()
}

fn descriptor(archive: &Path) -> Value {
    let mut archive = ZipArchive::new(File::open(archive).unwrap()).unwrap();
    let mut entry = archive.by_name(DESCRIPTOR).unwrap();
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn file_entry(path: &str, bytes: &[u8], mode: u32) -> Value {
    serde_json::json!({
        "path": path,
        "kind": "file",
        "sha256": digest(bytes),
        "size": bytes.len(),
        "mode": mode,
    })
}

fn initialize(root: &Path) -> Vec<i64> {
    fs::create_dir_all(root.join("chapters")).unwrap();
    fs::create_dir_all(root.join("uploads")).unwrap();
    fs::write(root.join("main.tex"), b"\\documentclass{article}\n").unwrap();
    fs::write(root.join("chapters/old.tex"), b"Historical chapter\n").unwrap();
    let mut history = History::create(root).unwrap();
    let first = history
        .capture(&settings(), "Ada", Some("Original"))
        .unwrap();
    fs::remove_file(root.join("chapters/old.tex")).unwrap();
    fs::write(
        root.join("main.tex"),
        b"\\documentclass{article}\n% revised\n",
    )
    .unwrap();
    let second = history.capture(&settings(), "Grace", None).unwrap();
    vec![first, second]
}

fn object_hash(root: &Path, revision: i64, path: &str) -> String {
    History::open(root)
        .unwrap()
        .revision(revision)
        .unwrap()
        .files
        .into_iter()
        .find(|file| file.path == path)
        .unwrap()
        .object
}

fn backup_fixture(parent: &Path) -> PathBuf {
    let project = parent.join("project");
    fs::create_dir(&project).unwrap();
    initialize(&project);
    let archive = parent.join("complete.zip");
    let cancel = AtomicBool::new(false);
    History::open(&project)
        .unwrap()
        .export_backup_zip(&archive, &cancel)
        .unwrap();
    archive
}

enum Change {
    Keep,
    Remove,
    Replace(Vec<u8>),
}

fn rewrite_archive(
    source: &Path,
    destination: &Path,
    change: &mut dyn FnMut(&str, &[u8]) -> Change,
    additions: &[(String, Vec<u8>)],
) {
    let mut input = ZipArchive::new(File::open(source).unwrap()).unwrap();
    let mut ordered = Vec::with_capacity(input.len());
    for index in 0..input.len() {
        ordered.push(input.by_index(index).unwrap().name().unwrap().into_owned());
    }
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .system(System::Unix)
        .last_modified_time(DateTime::default());
    let mut output = ZipWriter::new(File::create(destination).unwrap());
    for name in ordered {
        let mut entry = input.by_name(&name).unwrap();
        let directory = entry.is_dir();
        let permissions = entry
            .unix_mode()
            .unwrap_or(if directory { 0o755 } else { 0o644 })
            & 0o777;
        let mut bytes = Vec::new();
        if !directory {
            entry.read_to_end(&mut bytes).unwrap();
        }
        match change(&name, &bytes) {
            Change::Keep => {
                if directory {
                    output
                        .add_directory(
                            name.trim_end_matches('/'),
                            options.unix_permissions(permissions),
                        )
                        .unwrap();
                } else {
                    output
                        .start_file(name.as_str(), options.unix_permissions(permissions))
                        .unwrap();
                    output.write_all(&bytes).unwrap();
                }
            }
            Change::Remove => {}
            Change::Replace(replacement) => {
                output
                    .start_file(name.as_str(), options.unix_permissions(permissions))
                    .unwrap();
                output.write_all(&replacement).unwrap();
            }
        }
    }
    for (name, bytes) in additions {
        output
            .start_file(name.as_str(), options.unix_permissions(0o644))
            .unwrap();
        output.write_all(bytes).unwrap();
    }
    output.finish().unwrap();
}

fn assert_no_staging(directory: &Path, prefix: &str) {
    let leftovers: Vec<String> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(prefix))
        .collect();
    assert!(leftovers.is_empty(), "staging leftovers: {leftovers:?}");
}

#[test]
fn complete_backup_round_trip_preserves_identity_history_and_working_tree() {
    let parent = tempdir().unwrap();
    let project = parent.path().join("project");
    fs::create_dir(&project).unwrap();
    fs::create_dir(project.join("assets")).unwrap();
    fs::create_dir(project.join("uploads")).unwrap();
    fs::write(project.join("main.tex"), b"\\documentclass{article}\r\n").unwrap();
    fs::write(project.join("assets/figure.bin"), [0_u8, 1, 2, 255, 254]).unwrap();
    let mut history = History::create(&project).unwrap();
    let project_id = history.project_id().to_owned();
    let first = history
        .capture(&settings(), "Ada", Some("Original"))
        .unwrap();
    fs::write(project.join("assets/figure.bin"), b"replacement-binary").unwrap();
    fs::write(
        project.join("main.tex"),
        b"\\documentclass{article}\n% text\n",
    )
    .unwrap();
    fs::set_permissions(project.join("main.tex"), Permissions::from_mode(0o640)).unwrap();
    let second = history.capture(&settings(), "Grace", None).unwrap();
    let third = history
        .capture(&settings(), "Linus", Some("Settled"))
        .unwrap();
    assert!(third > second && second > first);

    let output = tempdir().unwrap();
    let archive = output.path().join("complete.zip");
    let cancel = AtomicBool::new(false);
    history.export_backup_zip(&archive, &cancel).unwrap();
    assert_no_staging(output.path(), ".openlatex-backup-archive-");
    assert_no_staging(output.path(), ".openlatex-copy-");

    let mut names_source = ZipArchive::new(File::open(&archive).unwrap()).unwrap();
    let entries = names(&mut names_source);
    assert!(
        entries
            .iter()
            .any(|name| name == ".openlatex/history.sqlite")
    );
    assert!(
        entries
            .iter()
            .any(|name| name == ".openlatex/manifest.json")
    );
    assert!(entries.iter().any(|name| name == "uploads/"));
    assert!(entries.iter().any(|name| name == "assets/figure.bin"));
    assert!(!entries.iter().any(|name| name.contains("writer.lock")));
    assert!(
        !entries
            .iter()
            .any(|name| name.contains("history.sqlite-journal"))
    );

    drop(history);
    let restored_parent = tempdir().unwrap();
    let destination = restored_parent.path().join("restored");
    let restored_id = restore_backup_zip(&archive, &destination, &cancel).unwrap();
    assert_eq!(restored_id, project_id);
    assert_no_staging(restored_parent.path(), ".openlatex-backup-restore-");

    let restored = History::open(&destination).unwrap();
    assert_eq!(restored.project_id(), project_id);
    let oldest = restored.revision(first).unwrap();
    assert_eq!(oldest.actor, "Ada");
    assert_eq!(oldest.label.as_deref(), Some("Original"));
    assert_eq!(oldest.settings, settings());
    let middle = restored.revision(second).unwrap();
    assert_eq!(middle.actor, "Grace");
    assert!(middle.label.is_none());
    let latest = restored.latest_revision().unwrap().unwrap();
    assert_eq!(latest.number, third);
    assert_eq!(latest.label.as_deref(), Some("Settled"));
    let old_asset = oldest
        .files
        .iter()
        .find(|file| file.path == "assets/figure.bin")
        .unwrap();
    assert_eq!(
        restored.read_object(&old_asset.object).unwrap(),
        [0_u8, 1, 2, 255, 254]
    );
    let new_asset = latest
        .files
        .iter()
        .find(|file| file.path == "assets/figure.bin")
        .unwrap();
    assert_eq!(
        restored.read_object(&new_asset.object).unwrap(),
        b"replacement-binary"
    );
    assert_eq!(
        fs::read(destination.join("assets/figure.bin")).unwrap(),
        b"replacement-binary"
    );
    assert_eq!(
        fs::read(destination.join("main.tex")).unwrap(),
        b"\\documentclass{article}\n% text\n"
    );
    assert_eq!(mode(&destination.join("main.tex")), 0o640);
    assert!(destination.join("uploads").is_dir());
    let uploads = latest
        .directories
        .iter()
        .find(|directory| directory.path == "uploads")
        .unwrap();
    assert_eq!(mode(&destination.join("uploads")), uploads.mode);
    let manifest: Value =
        serde_json::from_slice(&fs::read(destination.join(".openlatex/manifest.json")).unwrap())
            .unwrap();
    assert!(manifest.get("origin").is_none());
    drop(restored);
    let reopened = History::open(&destination).unwrap();
    assert_eq!(reopened.project_id(), project_id);
}

#[test]
fn historical_versions_deleted_from_the_tree_survive_the_round_trip() {
    let parent = tempdir().unwrap();
    let project = parent.path().join("project");
    fs::create_dir(&project).unwrap();
    let revisions = initialize(&project);
    let deleted = object_hash(&project, revisions[0], "chapters/old.tex");
    let archive = parent.path().join("complete.zip");
    let cancel = AtomicBool::new(false);
    History::open(&project)
        .unwrap()
        .export_backup_zip(&archive, &cancel)
        .unwrap();
    assert!(
        !names(&mut ZipArchive::new(File::open(&archive).unwrap()).unwrap())
            .contains(&"chapters/old.tex".to_owned())
    );

    let target = tempdir().unwrap();
    let destination = target.path().join("restored");
    restore_backup_zip(&archive, &destination, &cancel).unwrap();
    let restored = History::open(&destination).unwrap();
    let original = restored.revision(revisions[0]).unwrap();
    let old = original
        .files
        .iter()
        .find(|file| file.path == "chapters/old.tex")
        .unwrap();
    assert_eq!(old.object, deleted);
    assert_eq!(
        restored.read_object(&deleted).unwrap(),
        b"Historical chapter\n"
    );
    assert!(!destination.join("chapters/old.tex").exists());
    assert!(destination.join("chapters").is_dir());
}

#[test]
fn recorded_origin_survives_a_complete_backup_and_restore() {
    let parent = tempdir().unwrap();
    let source = parent.path().join("source");
    fs::create_dir(&source).unwrap();
    initialize(&source);
    let origin_id = History::open(&source).unwrap().project_id().to_owned();
    let independent = parent.path().join("independent");
    let independent_id = History::open(&source)
        .unwrap()
        .copy_project(&independent)
        .unwrap();
    assert_ne!(independent_id, origin_id);
    let archive = parent.path().join("complete.zip");
    let cancel = AtomicBool::new(false);
    History::open(&independent)
        .unwrap()
        .export_backup_zip(&archive, &cancel)
        .unwrap();

    let target = tempdir().unwrap();
    let destination = target.path().join("restored");
    let restored_id = restore_backup_zip(&archive, &destination, &cancel).unwrap();
    assert_eq!(restored_id, independent_id);
    let manifest: Value =
        serde_json::from_slice(&fs::read(destination.join(".openlatex/manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["origin"]["projectId"], origin_id);
    assert_eq!(manifest["origin"]["revision"], 2);
    assert_eq!(
        History::open(&destination).unwrap().project_id(),
        independent_id
    );
}

#[test]
fn corrupt_history_database_is_rejected_without_creating_the_destination() {
    let parent = tempdir().unwrap();
    let archive = backup_fixture(parent.path());
    let garbage = b"this is not a sqlite database".to_vec();
    let mut value = descriptor(&archive);
    for entry in value["entries"].as_array_mut().unwrap() {
        if entry["path"] == ".openlatex/history.sqlite" {
            entry["sha256"] = Value::from(digest(&garbage));
            entry["size"] = Value::from(garbage.len());
        }
    }
    let tampered = parent.path().join("corrupt.zip");
    rewrite_archive(
        &archive,
        &tampered,
        &mut |name: &str, _: &[u8]| {
            if name == ".openlatex/history.sqlite" {
                Change::Replace(garbage.clone())
            } else if name == DESCRIPTOR {
                Change::Replace(serde_json::to_vec(&value).unwrap())
            } else {
                Change::Keep
            }
        },
        &[],
    );

    let target = tempdir().unwrap();
    let destination = target.path().join("restored");
    let cancel = AtomicBool::new(false);
    assert!(restore_backup_zip(&tampered, &destination, &cancel).is_err());
    assert!(!destination.exists());
    assert_no_staging(target.path(), ".openlatex-backup-restore-");
}

#[test]
fn missing_retained_object_is_rejected() {
    let parent = tempdir().unwrap();
    let archive = backup_fixture(parent.path());
    let object = object_hash(&parent.path().join("project"), 1, "chapters/old.tex");
    let tampered = parent.path().join("missing.zip");
    let entry = format!(".openlatex/objects/{object}");
    rewrite_archive(
        &archive,
        &tampered,
        &mut |name: &str, _: &[u8]| {
            if name == entry.as_str() {
                Change::Remove
            } else {
                Change::Keep
            }
        },
        &[],
    );
    let target = tempdir().unwrap();
    let destination = target.path().join("restored");
    let cancel = AtomicBool::new(false);
    assert!(restore_backup_zip(&tampered, &destination, &cancel).is_err());
    assert!(!destination.exists());
    assert_no_staging(target.path(), ".openlatex-backup-restore-");
}

#[test]
fn tampered_object_content_is_rejected() {
    let parent = tempdir().unwrap();
    let archive = backup_fixture(parent.path());
    let object = object_hash(&parent.path().join("project"), 1, "chapters/old.tex");
    let entry = format!(".openlatex/objects/{object}");
    let tampered = parent.path().join("tampered.zip");
    rewrite_archive(
        &archive,
        &tampered,
        &mut |name: &str, _: &[u8]| {
            if name == entry.as_str() {
                Change::Replace(b"tampered historical bytes".to_vec())
            } else {
                Change::Keep
            }
        },
        &[],
    );
    let target = tempdir().unwrap();
    let destination = target.path().join("restored");
    let cancel = AtomicBool::new(false);
    assert!(restore_backup_zip(&tampered, &destination, &cancel).is_err());
    assert!(!destination.exists());
    assert_no_staging(target.path(), ".openlatex-backup-restore-");
}

#[test]
fn newer_descriptor_version_is_rejected_without_touching_the_destination() {
    let parent = tempdir().unwrap();
    let archive = backup_fixture(parent.path());
    let mut value = descriptor(&archive);
    value["formatVersion"] = Value::from(2);
    let newer = parent.path().join("newer.zip");
    let serialized = serde_json::to_vec(&value).unwrap();
    rewrite_archive(
        &archive,
        &newer,
        &mut |name: &str, _: &[u8]| {
            if name == DESCRIPTOR {
                Change::Replace(serialized.clone())
            } else {
                Change::Keep
            }
        },
        &[],
    );
    let target = tempdir().unwrap();
    let destination = target.path().join("restored");
    let cancel = AtomicBool::new(false);
    assert!(restore_backup_zip(&newer, &destination, &cancel).is_err());
    assert!(!destination.exists());
    assert_no_staging(target.path(), ".openlatex-backup-restore-");
}

#[test]
fn traversal_paths_are_rejected_before_anything_is_written() {
    let parent = tempdir().unwrap();
    let archive = backup_fixture(parent.path());
    let payload = b"escape".to_vec();
    let mut value = descriptor(&archive);
    value["entries"]
        .as_array_mut()
        .unwrap()
        .push(file_entry("../escape.txt", &payload, 0o644));
    let serialized = serde_json::to_vec(&value).unwrap();
    let tampered = parent.path().join("traversal.zip");
    rewrite_archive(
        &archive,
        &tampered,
        &mut |name: &str, _: &[u8]| {
            if name == DESCRIPTOR {
                Change::Replace(serialized.clone())
            } else {
                Change::Keep
            }
        },
        &[("../escape.txt".to_owned(), payload.clone())],
    );
    let target = tempdir().unwrap();
    let destination = target.path().join("restored");
    let cancel = AtomicBool::new(false);
    assert!(restore_backup_zip(&tampered, &destination, &cancel).is_err());
    assert!(!destination.exists());
    assert!(!target.path().join("escape.txt").exists());
    assert!(!parent.path().join("escape.txt").exists());
    assert_no_staging(target.path(), ".openlatex-backup-restore-");
}

#[test]
fn existing_destination_is_never_replaced() {
    let parent = tempdir().unwrap();
    let archive = backup_fixture(parent.path());
    let target = tempdir().unwrap();
    let destination = target.path().join("existing");
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("keep.txt"), b"Unrelated").unwrap();
    let cancel = AtomicBool::new(false);
    assert!(restore_backup_zip(&archive, &destination, &cancel).is_err());
    assert_eq!(
        fs::read(destination.join("keep.txt")).unwrap(),
        b"Unrelated"
    );
    assert!(!destination.join(".openlatex").exists());
}

#[test]
fn cancelled_export_and_restore_leave_no_partial_outputs() {
    let parent = tempdir().unwrap();
    let project = parent.path().join("project");
    fs::create_dir(&project).unwrap();
    initialize(&project);
    let history = History::open(&project).unwrap();
    let cancelled = AtomicBool::new(true);
    let archive = parent.path().join("cancelled.zip");
    let error = history.export_backup_zip(&archive, &cancelled).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
    assert!(!archive.exists());
    assert_no_staging(parent.path(), ".openlatex-backup-archive-");
    assert_no_staging(parent.path(), ".openlatex-copy-");

    let cancel = AtomicBool::new(false);
    let complete = parent.path().join("complete.zip");
    history.export_backup_zip(&complete, &cancel).unwrap();
    drop(history);
    let target = tempdir().unwrap();
    let destination = target.path().join("restored");
    let error = restore_backup_zip(&complete, &destination, &cancelled).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
    assert!(!destination.exists());
    assert_no_staging(target.path(), ".openlatex-backup-restore-");
}

#[test]
fn unfinished_restore_intent_blocks_a_complete_backup() {
    let parent = tempdir().unwrap();
    let project = parent.path().join("project");
    fs::create_dir(&project).unwrap();
    let revisions = initialize(&project);
    let history = History::open(&project).unwrap();
    {
        let database =
            rusqlite::Connection::open(project.join(".openlatex/history.sqlite")).unwrap();
        database
            .execute(
                "INSERT INTO pending_restore (singleton,revision,baseline,token) VALUES (1,?1,?2,?3)",
                rusqlite::params![revisions[0], revisions[0], "0".repeat(32)],
            )
            .unwrap();
    }
    let archive = parent.path().join("blocked.zip");
    let cancel = AtomicBool::new(false);
    assert!(history.export_backup_zip(&archive, &cancel).is_err());
    assert!(!archive.exists());
    assert_no_staging(parent.path(), ".openlatex-backup-archive-");
    assert_no_staging(parent.path(), ".openlatex-copy-");
    drop(history);
}

#[test]
fn unknown_history_metadata_is_rejected() {
    let parent = tempdir().unwrap();
    let archive = backup_fixture(parent.path());
    let payload = b"ephemeral".to_vec();
    let mut value = descriptor(&archive);
    value["entries"].as_array_mut().unwrap().push(file_entry(
        ".openlatex/writer.lock",
        &payload,
        0o600,
    ));
    let serialized = serde_json::to_vec(&value).unwrap();
    let tampered = parent.path().join("metadata.zip");
    rewrite_archive(
        &archive,
        &tampered,
        &mut |name: &str, _: &[u8]| {
            if name == DESCRIPTOR {
                Change::Replace(serialized.clone())
            } else {
                Change::Keep
            }
        },
        &[(".openlatex/writer.lock".to_owned(), payload.clone())],
    );
    let target = tempdir().unwrap();
    let destination = target.path().join("restored");
    let cancel = AtomicBool::new(false);
    assert!(restore_backup_zip(&tampered, &destination, &cancel).is_err());
    assert!(!destination.exists());
}

#[test]
fn unreferenced_objects_are_rejected() {
    let parent = tempdir().unwrap();
    let archive = backup_fixture(parent.path());
    let payload = b"unreferenced payload".to_vec();
    let hash = digest(&payload);
    let entry = format!(".openlatex/objects/{hash}");
    let mut value = descriptor(&archive);
    value["entries"]
        .as_array_mut()
        .unwrap()
        .push(file_entry(&entry, &payload, 0o600));
    let serialized = serde_json::to_vec(&value).unwrap();
    let tampered = parent.path().join("extra-object.zip");
    rewrite_archive(
        &archive,
        &tampered,
        &mut |name: &str, _: &[u8]| {
            if name == DESCRIPTOR {
                Change::Replace(serialized.clone())
            } else {
                Change::Keep
            }
        },
        &[(entry.clone(), payload.clone())],
    );
    let target = tempdir().unwrap();
    let destination = target.path().join("restored");
    let cancel = AtomicBool::new(false);
    assert!(restore_backup_zip(&tampered, &destination, &cancel).is_err());
    assert!(!destination.exists());
    assert_no_staging(target.path(), ".openlatex-backup-restore-");
}

#[test]
fn case_colliding_entries_are_rejected() {
    let parent = tempdir().unwrap();
    let archive = backup_fixture(parent.path());
    let payload = b"colliding".to_vec();
    let mut value = descriptor(&archive);
    value["entries"]
        .as_array_mut()
        .unwrap()
        .push(file_entry("MAIN.tex", &payload, 0o644));
    let serialized = serde_json::to_vec(&value).unwrap();
    let tampered = parent.path().join("case.zip");
    rewrite_archive(
        &archive,
        &tampered,
        &mut |name: &str, _: &[u8]| {
            if name == DESCRIPTOR {
                Change::Replace(serialized.clone())
            } else {
                Change::Keep
            }
        },
        &[("MAIN.tex".to_owned(), payload.clone())],
    );
    let target = tempdir().unwrap();
    let destination = target.path().join("restored");
    let cancel = AtomicBool::new(false);
    assert!(restore_backup_zip(&tampered, &destination, &cancel).is_err());
    assert!(!destination.exists());
}

#[test]
fn unicode_normalization_aliases_are_rejected() {
    let parent = tempdir().unwrap();
    let archive = backup_fixture(parent.path());
    let composed = b"composed".to_vec();
    let decomposed = b"decomposed".to_vec();
    let composed_name = "caf\u{e9}.tex";
    let decomposed_name = "cafe\u{301}.tex";
    let mut value = descriptor(&archive);
    value["entries"]
        .as_array_mut()
        .unwrap()
        .push(file_entry(composed_name, &composed, 0o644));
    value["entries"]
        .as_array_mut()
        .unwrap()
        .push(file_entry(decomposed_name, &decomposed, 0o644));
    let serialized = serde_json::to_vec(&value).unwrap();
    let tampered = parent.path().join("unicode.zip");
    rewrite_archive(
        &archive,
        &tampered,
        &mut |name: &str, _: &[u8]| {
            if name == DESCRIPTOR {
                Change::Replace(serialized.clone())
            } else {
                Change::Keep
            }
        },
        &[
            (composed_name.to_owned(), composed.clone()),
            (decomposed_name.to_owned(), decomposed.clone()),
        ],
    );
    let target = tempdir().unwrap();
    let destination = target.path().join("restored");
    let cancel = AtomicBool::new(false);
    assert!(restore_backup_zip(&tampered, &destination, &cancel).is_err());
    assert!(!destination.exists());
}

#[test]
fn project_without_a_recorded_revision_cannot_be_backed_up() {
    let parent = tempdir().unwrap();
    let project = parent.path().join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("main.tex"), b"Uncaptured").unwrap();
    let history = History::create(&project).unwrap();
    let archive = parent.path().join("empty.zip");
    let cancel = AtomicBool::new(false);
    assert!(history.export_backup_zip(&archive, &cancel).is_err());
    assert!(!archive.exists());
    assert_no_staging(parent.path(), ".openlatex-backup-archive-");
    assert_no_staging(parent.path(), ".openlatex-copy-");
}
