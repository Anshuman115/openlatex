use openlatex_history::{
    History, MAX_ASSET_BYTES, ProjectSettings, RestoredFile, SourceReference, TreeChange,
};
use std::{fs, io};
use tempfile::tempdir;

fn settings() -> ProjectSettings {
    ProjectSettings {
        root_file: "main.tex".into(),
        engine: "pdflatex".into(),
        runtime: "fixture-2026".into(),
    }
}

fn text(contents: &str) -> Vec<u8> {
    contents.as_bytes().to_vec()
}

#[test]
fn creating_a_file_and_folder_records_revisions_that_reopen_unchanged() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Root\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let folder = history
        .apply_tree_change(
            base,
            TreeChange::CreateDirectory {
                path: "chapters".into(),
                mode: 0o755,
            },
            "Ada",
        )
        .unwrap();
    assert!(folder > base);
    assert!(project.path().join("chapters").is_dir());
    let file = history
        .apply_tree_change(
            folder,
            TreeChange::CreateFile {
                path: "chapters/intro.tex".into(),
                contents: text("Intro\n"),
                mode: 0o644,
            },
            "Ada",
        )
        .unwrap();
    assert!(file > folder);
    assert_eq!(
        fs::read(project.path().join("chapters/intro.tex")).unwrap(),
        b"Intro\n"
    );
    let revision = history.revision(file).unwrap();
    assert_eq!(revision.event_type, "create_file");
    assert_eq!(revision.actor, "Ada");
    let intro = revision
        .files
        .iter()
        .find(|entry| entry.path == "chapters/intro.tex")
        .unwrap();
    assert_eq!(intro.id.len(), 32);
    #[cfg(unix)]
    assert_eq!(intro.mode, 0o644);
    let object = intro.object.clone();
    assert_eq!(history.read_object(&object).unwrap(), b"Intro\n");
    assert!(
        revision
            .directories
            .iter()
            .any(|directory| directory.path == "chapters")
    );
    drop(history);
    let reopened = History::open(project.path()).unwrap();
    let latest = reopened.latest_revision().unwrap().unwrap();
    assert_eq!(latest.number, file);
    assert_eq!(latest.event_type, "create_file");
    assert_eq!(
        reopened
            .revision(latest.number)
            .unwrap()
            .files
            .iter()
            .find(|entry| entry.path == "chapters/intro.tex")
            .unwrap()
            .object,
        object
    );
}

#[test]
fn tree_changes_deserialize_from_camel_case_kind_and_fields() {
    let change: TreeChange = serde_json::from_str(
        r#"{"kind":"createFile","path":"notes.tex","contents":[65,66],"mode":420}"#,
    )
    .unwrap();
    assert_eq!(
        change,
        TreeChange::CreateFile {
            path: "notes.tex".into(),
            contents: vec![65, 66],
            mode: 420,
        }
    );
    let change: TreeChange = serde_json::from_str(
        r#"{"kind":"rename","fileOrDirectoryId":"00112233445566778899aabbccddeeff","destination":"chapters/notes.tex"}"#,
    )
    .unwrap();
    assert_eq!(
        change,
        TreeChange::Rename {
            file_or_directory_id: "00112233445566778899aabbccddeeff".into(),
            destination: "chapters/notes.tex".into(),
        }
    );
    let change: TreeChange = serde_json::from_str(
        r#"{"kind":"setSettings","settings":{"rootFile":"main.tex","engine":"xelatex","runtime":"fixture-2026"}}"#,
    )
    .unwrap();
    assert_eq!(
        change,
        TreeChange::SetSettings {
            settings: ProjectSettings {
                root_file: "main.tex".into(),
                engine: "xelatex".into(),
                runtime: "fixture-2026".into(),
            },
        }
    );
}

#[test]
fn renaming_a_file_keeps_its_identity_and_leaves_source_references_alone() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::create_dir(project.path().join("figures")).unwrap();
    fs::write(project.path().join("figures/plot.pdf"), b"%PDF-1.7\n").unwrap();
    fs::write(
        project.path().join("main.tex"),
        b"\\input{chapters/intro}\n\\includegraphics{figures/plot.pdf}\n% \\input{chapters/ignored}\n",
    )
    .unwrap();
    fs::write(
        project.path().join("chapters/part.tex"),
        b"Nested \\input{intro}\n",
    )
    .unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Intro\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let captured = history.revision(base).unwrap();
    let intro = captured
        .files
        .iter()
        .find(|file| file.path == "chapters/intro.tex")
        .unwrap()
        .clone();
    let main = captured
        .files
        .iter()
        .find(|file| file.path == "main.tex")
        .unwrap()
        .clone();

    let impact = history.reference_impact("chapters/intro.tex").unwrap();
    assert_eq!(impact.len(), 2);
    assert!(impact.iter().any(|reference| {
        *reference
            == SourceReference {
                file_id: main.id.clone(),
                path: "main.tex".into(),
                line: 1,
                command: "input".into(),
                reference: "chapters/intro".into(),
            }
    }));
    assert!(
        impact
            .iter()
            .any(|reference| reference.path == "chapters/part.tex"
                && reference.line == 1
                && reference.reference == "intro")
    );
    assert_eq!(
        history.reference_impact("figures/plot.pdf").unwrap(),
        vec![SourceReference {
            file_id: main.id.clone(),
            path: "main.tex".into(),
            line: 2,
            command: "includegraphics".into(),
            reference: "figures/plot.pdf".into(),
        }]
    );
    assert!(
        history
            .reference_impact("chapters/ignored.tex")
            .unwrap()
            .is_empty()
    );

    let renamed = history
        .apply_tree_change(
            base,
            TreeChange::Rename {
                file_or_directory_id: intro.id.clone(),
                destination: "chapters/moved.tex".into(),
            },
            "Ada",
        )
        .unwrap();
    assert_eq!(
        fs::read(project.path().join("chapters/moved.tex")).unwrap(),
        b"Intro\n"
    );
    assert!(!project.path().join("chapters/intro.tex").exists());
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"\\input{chapters/intro}\n\\includegraphics{figures/plot.pdf}\n% \\input{chapters/ignored}\n"
    );
    let revision = history.revision(renamed).unwrap();
    assert_eq!(revision.event_type, "rename");
    let moved = revision
        .files
        .iter()
        .find(|file| file.path == "chapters/moved.tex")
        .unwrap();
    assert_eq!(moved.id, intro.id);
    assert_eq!(moved.object, intro.object);
    let original = history.revision(base).unwrap();
    assert!(
        original
            .files
            .iter()
            .any(|file| file.path == "chapters/intro.tex" && file.id == intro.id)
    );
    assert!(
        history
            .reference_impact("chapters/moved.tex")
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        history
            .reference_impact("chapters/intro.tex")
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn renaming_a_folder_moves_descendants_with_their_recorded_identities() {
    let project = tempdir().unwrap();
    fs::create_dir_all(project.path().join("chapters/sub")).unwrap();
    fs::write(project.path().join("main.tex"), b"Root\n").unwrap();
    fs::write(
        project.path().join("chapters/sub/intro.tex"),
        b"Nested intro\n",
    )
    .unwrap();
    fs::write(project.path().join("chapters/part.tex"), b"Part\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let captured = history.revision(base).unwrap();
    let chapters = captured
        .directories
        .iter()
        .find(|directory| directory.path == "chapters")
        .unwrap()
        .id
        .clone();
    let sub = captured
        .directories
        .iter()
        .find(|directory| directory.path == "chapters/sub")
        .unwrap()
        .id
        .clone();
    let nested = captured
        .files
        .iter()
        .find(|file| file.path == "chapters/sub/intro.tex")
        .unwrap()
        .id
        .clone();
    let area = history
        .apply_tree_change(
            base,
            TreeChange::CreateDirectory {
                path: "area".into(),
                mode: 0o755,
            },
            "Ada",
        )
        .unwrap();
    let moved = history
        .apply_tree_change(
            area,
            TreeChange::Rename {
                file_or_directory_id: chapters.clone(),
                destination: "area/chapters".into(),
            },
            "Ada",
        )
        .unwrap();
    assert!(project.path().join("area/chapters/sub/intro.tex").is_file());
    assert!(!project.path().join("chapters").exists());
    let revision = history.revision(moved).unwrap();
    assert_eq!(
        revision
            .directories
            .iter()
            .find(|directory| directory.path == "area/chapters")
            .unwrap()
            .id,
        chapters
    );
    assert_eq!(
        revision
            .directories
            .iter()
            .find(|directory| directory.path == "area/chapters/sub")
            .unwrap()
            .id,
        sub
    );
    assert_eq!(
        revision
            .files
            .iter()
            .find(|file| file.path == "area/chapters/sub/intro.tex")
            .unwrap()
            .id,
        nested
    );
    assert_eq!(
        fs::read(project.path().join("area/chapters/sub/intro.tex")).unwrap(),
        b"Nested intro\n"
    );

    let inside = history
        .apply_tree_change(
            moved,
            TreeChange::Rename {
                file_or_directory_id: chapters,
                destination: "area/chapters/sub/again".into(),
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(inside.kind(), io::ErrorKind::InvalidInput);
    assert!(project.path().join("area/chapters/sub/intro.tex").is_file());
}

#[test]
fn conflicting_creates_and_renames_preserve_every_existing_file() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("main.tex"), b"Root\n").unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Intro\n").unwrap();
    fs::write(project.path().join("chapters/notes.tex"), b"Notes\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let notes = history
        .revision(base)
        .unwrap()
        .files
        .into_iter()
        .find(|file| file.path == "chapters/notes.tex")
        .unwrap()
        .id;

    let onto_existing = history
        .apply_tree_change(
            base,
            TreeChange::Rename {
                file_or_directory_id: notes.clone(),
                destination: "chapters/intro.tex".into(),
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(onto_existing.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        fs::read(project.path().join("chapters/intro.tex")).unwrap(),
        b"Intro\n"
    );
    assert_eq!(
        fs::read(project.path().join("chapters/notes.tex")).unwrap(),
        b"Notes\n"
    );
    assert_eq!(history.latest_revision().unwrap().unwrap().number, base);

    let create_existing = history
        .apply_tree_change(
            base,
            TreeChange::CreateFile {
                path: "chapters/notes.tex".into(),
                contents: text("Overwrite\n"),
                mode: 0o644,
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(create_existing.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        fs::read(project.path().join("chapters/notes.tex")).unwrap(),
        b"Notes\n"
    );

    let case_alias = history
        .apply_tree_change(
            base,
            TreeChange::CreateFile {
                path: "chapters/Notes.tex".into(),
                contents: text("Alias\n"),
                mode: 0o644,
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(case_alias.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        fs::read(project.path().join("chapters/notes.tex")).unwrap(),
        b"Notes\n"
    );

    let case_only_name = history
        .apply_tree_change(
            base,
            TreeChange::Rename {
                file_or_directory_id: notes,
                destination: "Main.tex".into(),
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(case_only_name.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Root\n"
    );
    assert_eq!(
        fs::read(project.path().join("chapters/notes.tex")).unwrap(),
        b"Notes\n"
    );
    assert_eq!(history.latest_revision().unwrap().unwrap().number, base);
}

#[test]
fn external_files_are_never_overwritten_or_captured_by_a_tree_change() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("main.tex"), b"Root\n").unwrap();
    fs::write(project.path().join("chapters/notes.tex"), b"Notes\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let notes = history
        .revision(base)
        .unwrap()
        .files
        .into_iter()
        .find(|file| file.path == "chapters/notes.tex")
        .unwrap()
        .id;

    fs::write(project.path().join("chapters/added.tex"), b"External").unwrap();
    let error = history
        .apply_tree_change(
            base,
            TreeChange::CreateFile {
                path: "chapters/added.tex".into(),
                contents: text("Recorded"),
                mode: 0o644,
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        fs::read(project.path().join("chapters/added.tex")).unwrap(),
        b"External"
    );
    fs::remove_file(project.path().join("chapters/added.tex")).unwrap();

    fs::write(project.path().join("main.tex"), b"Edited elsewhere").unwrap();
    let error = history
        .apply_tree_change(
            base,
            TreeChange::Rename {
                file_or_directory_id: notes,
                destination: "chapters/moved.tex".into(),
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Edited elsewhere"
    );
    assert_eq!(
        fs::read(project.path().join("chapters/notes.tex")).unwrap(),
        b"Notes\n"
    );
    assert_eq!(history.latest_revision().unwrap().unwrap().number, base);
}

#[test]
fn renaming_the_root_file_or_its_folder_updates_the_recorded_root_path() {
    let project = tempdir().unwrap();
    fs::create_dir_all(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("chapters/main.tex"), b"Root\n").unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Intro\n").unwrap();
    let nested_settings = ProjectSettings {
        root_file: "chapters/main.tex".into(),
        ..settings()
    };
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&nested_settings, "Ada", None).unwrap();
    let chapters = history
        .revision(base)
        .unwrap()
        .directories
        .into_iter()
        .find(|directory| directory.path == "chapters")
        .unwrap()
        .id;
    let content = history
        .apply_tree_change(
            base,
            TreeChange::CreateDirectory {
                path: "content".into(),
                mode: 0o755,
            },
            "Ada",
        )
        .unwrap();
    let moved = history
        .apply_tree_change(
            content,
            TreeChange::Rename {
                file_or_directory_id: chapters,
                destination: "content/chapters".into(),
            },
            "Ada",
        )
        .unwrap();
    assert_eq!(
        history.revision(moved).unwrap().settings.root_file,
        "content/chapters/main.tex"
    );
    assert_eq!(
        fs::read(project.path().join("content/chapters/main.tex")).unwrap(),
        b"Root\n"
    );

    let root = history
        .revision(moved)
        .unwrap()
        .files
        .into_iter()
        .find(|file| file.path == "content/chapters/main.tex")
        .unwrap()
        .id;
    let renamed = history
        .apply_tree_change(
            moved,
            TreeChange::Rename {
                file_or_directory_id: root,
                destination: "content/chapters/root.tex".into(),
            },
            "Ada",
        )
        .unwrap();
    let revision = history.revision(renamed).unwrap();
    assert_eq!(revision.settings.root_file, "content/chapters/root.tex");
    assert!(project.path().join("content/chapters/root.tex").is_file());
}

#[test]
fn a_deleted_folder_and_file_are_restored_from_their_recorded_identities() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("main.tex"), b"Root\n").unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Intro\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let captured = history.revision(base).unwrap();
    let chapters = captured
        .directories
        .iter()
        .find(|directory| directory.path == "chapters")
        .unwrap()
        .id
        .clone();
    let intro = captured
        .files
        .iter()
        .find(|file| file.path == "chapters/intro.tex")
        .unwrap()
        .id
        .clone();

    let deleted = history
        .apply_tree_change(
            base,
            TreeChange::Delete {
                file_or_directory_id: chapters.clone(),
            },
            "Ada",
        )
        .unwrap();
    assert!(!project.path().join("chapters").exists());
    let revision = history.revision(deleted).unwrap();
    assert_eq!(revision.event_type, "delete");
    assert!(
        revision
            .files
            .iter()
            .all(|file| file.path != "chapters/intro.tex")
    );

    let restored: RestoredFile = history.restore_file(base, &intro, "Grace").unwrap();
    assert!(restored.revision > deleted);
    assert_eq!(restored.file_id, intro);
    assert_eq!(restored.path, "chapters/intro.tex");
    assert_eq!(
        fs::read(project.path().join("chapters/intro.tex")).unwrap(),
        b"Intro\n"
    );
    let revision = history.revision(restored.revision).unwrap();
    assert_eq!(revision.event_type, "restore_file");
    assert_eq!(revision.actor, "Grace");
    assert_eq!(
        revision
            .directories
            .iter()
            .find(|directory| directory.path == "chapters")
            .unwrap()
            .id,
        chapters
    );
    assert_eq!(
        revision
            .files
            .iter()
            .find(|file| file.path == "chapters/intro.tex")
            .unwrap()
            .id,
        intro
    );
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Root\n"
    );
}

#[test]
fn restoring_a_file_uses_its_current_path_when_its_identity_moved() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("main.tex"), b"Root\n").unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Intro v1\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let intro = history
        .revision(base)
        .unwrap()
        .files
        .into_iter()
        .find(|file| file.path == "chapters/intro.tex")
        .unwrap()
        .id;
    history
        .apply_tree_change(
            base,
            TreeChange::ReplaceAsset {
                file_id: intro.clone(),
                contents: text("Intro v2\n"),
            },
            "Ada",
        )
        .unwrap();
    let renamed = history
        .apply_tree_change(
            base + 1,
            TreeChange::Rename {
                file_or_directory_id: intro.clone(),
                destination: "chapters/renamed.tex".into(),
            },
            "Ada",
        )
        .unwrap();
    assert_eq!(
        fs::read(project.path().join("chapters/renamed.tex")).unwrap(),
        b"Intro v2\n"
    );
    let restored = history.restore_file(base, &intro, "Ada").unwrap();
    assert_eq!(restored.revision, renamed + 1);
    assert_eq!(restored.path, "chapters/renamed.tex");
    assert_eq!(
        fs::read(project.path().join("chapters/renamed.tex")).unwrap(),
        b"Intro v1\n"
    );
    assert!(!project.path().join("chapters/intro.tex").exists());
    assert_eq!(
        history
            .revision(restored.revision)
            .unwrap()
            .files
            .iter()
            .find(|file| file.path == "chapters/renamed.tex")
            .unwrap()
            .id,
        intro
    );
}

#[test]
fn restoring_a_file_never_replaces_a_different_file_at_its_recorded_path() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("main.tex"), b"Root\n").unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Original\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let intro = history
        .revision(base)
        .unwrap()
        .files
        .into_iter()
        .find(|file| file.path == "chapters/intro.tex")
        .unwrap()
        .id;
    history
        .apply_tree_change(
            base,
            TreeChange::Delete {
                file_or_directory_id: intro.clone(),
            },
            "Ada",
        )
        .unwrap();
    let replaced = history
        .apply_tree_change(
            base + 1,
            TreeChange::CreateFile {
                path: "chapters/intro.tex".into(),
                contents: text("Replacement\n"),
                mode: 0o644,
            },
            "Ada",
        )
        .unwrap();
    let error = history.restore_file(base, &intro, "Ada").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        fs::read(project.path().join("chapters/intro.tex")).unwrap(),
        b"Replacement\n"
    );
    let latest = history.latest_revision().unwrap().unwrap();
    assert_eq!(latest.number, replaced);
    assert!(
        latest
            .files
            .iter()
            .all(|file| file.path != "chapters/intro.tex" || file.id != intro)
    );
}

#[test]
fn the_root_file_and_the_folder_holding_it_cannot_be_deleted() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("chapters/main.tex"), b"Root\n").unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Intro\n").unwrap();
    let nested_settings = ProjectSettings {
        root_file: "chapters/main.tex".into(),
        ..settings()
    };
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&nested_settings, "Ada", None).unwrap();
    let captured = history.revision(base).unwrap();
    let root = captured
        .files
        .iter()
        .find(|file| file.path == "chapters/main.tex")
        .unwrap()
        .id
        .clone();
    let chapters = captured
        .directories
        .iter()
        .find(|directory| directory.path == "chapters")
        .unwrap()
        .id
        .clone();

    let root_error = history
        .apply_tree_change(
            base,
            TreeChange::Delete {
                file_or_directory_id: root,
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(root_error.kind(), io::ErrorKind::InvalidInput);
    assert!(root_error.to_string().contains("root file"));
    assert!(root_error.to_string().contains("Choose another root file"));
    assert!(project.path().join("chapters/main.tex").is_file());

    let folder_error = history
        .apply_tree_change(
            base,
            TreeChange::Delete {
                file_or_directory_id: chapters,
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(folder_error.kind(), io::ErrorKind::InvalidInput);
    assert!(folder_error.to_string().contains("root file"));
    assert!(project.path().join("chapters/main.tex").is_file());
    assert_eq!(history.latest_revision().unwrap().unwrap().number, base);
}

#[test]
fn deleting_the_previous_root_file_is_allowed_after_a_replacement_root_is_chosen() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("main.tex"), b"Root\n").unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Intro\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let revision = history.revision(base).unwrap();
    let root = revision
        .files
        .iter()
        .find(|file| file.path == "main.tex")
        .unwrap()
        .id
        .clone();
    let chosen = history
        .apply_tree_change(
            base,
            TreeChange::SetSettings {
                settings: ProjectSettings {
                    root_file: "chapters/intro.tex".into(),
                    ..settings()
                },
            },
            "Ada",
        )
        .unwrap();
    let deleted = history
        .apply_tree_change(
            chosen,
            TreeChange::Delete {
                file_or_directory_id: root,
            },
            "Ada",
        )
        .unwrap();
    assert!(!project.path().join("main.tex").exists());
    assert_eq!(
        history.revision(deleted).unwrap().settings.root_file,
        "chapters/intro.tex"
    );
}

#[test]
fn settings_changes_require_a_supported_engine_and_a_tracked_root_file() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("main.tex"), b"Root\n").unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Intro\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();

    let missing_root = history
        .apply_tree_change(
            base,
            TreeChange::SetSettings {
                settings: ProjectSettings {
                    root_file: "missing.tex".into(),
                    ..settings()
                },
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(missing_root.kind(), io::ErrorKind::NotFound);

    let unsupported_engine = history
        .apply_tree_change(
            base,
            TreeChange::SetSettings {
                settings: ProjectSettings {
                    engine: "latex".into(),
                    ..settings()
                },
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(unsupported_engine.kind(), io::ErrorKind::InvalidData);

    let empty_runtime = history
        .apply_tree_change(
            base,
            TreeChange::SetSettings {
                settings: ProjectSettings {
                    runtime: String::new(),
                    ..settings()
                },
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(empty_runtime.kind(), io::ErrorKind::InvalidData);

    assert_eq!(
        history
            .apply_tree_change(
                base,
                TreeChange::SetSettings {
                    settings: settings()
                },
                "Ada"
            )
            .unwrap(),
        base
    );

    let changed = history
        .apply_tree_change(
            base,
            TreeChange::SetSettings {
                settings: ProjectSettings {
                    root_file: "chapters/intro.tex".into(),
                    engine: "xelatex".into(),
                    ..settings()
                },
            },
            "Ada",
        )
        .unwrap();
    let revision = history.revision(changed).unwrap();
    assert_eq!(revision.event_type, "settings");
    assert_eq!(revision.settings.root_file, "chapters/intro.tex");
    assert_eq!(revision.settings.engine, "xelatex");

    let undone = history.restore(base, "Ada").unwrap();
    let revision = history.revision(undone).unwrap();
    assert_eq!(revision.event_type, "restore");
    assert_eq!(revision.settings, settings());
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Root\n"
    );
}

#[test]
fn asset_replacement_is_bounded_and_text_assets_must_be_utf8() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("figures")).unwrap();
    fs::write(project.path().join("main.tex"), b"Root\n").unwrap();
    fs::write(
        project.path().join("figures/plot.png"),
        b"\x89PNG\r\n\x1a\n\0binary",
    )
    .unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let captured = history.revision(base).unwrap();
    let plot = captured
        .files
        .iter()
        .find(|file| file.path == "figures/plot.png")
        .unwrap()
        .id
        .clone();
    let root = captured
        .files
        .iter()
        .find(|file| file.path == "main.tex")
        .unwrap()
        .id
        .clone();

    let replaced = history
        .apply_tree_change(
            base,
            TreeChange::ReplaceAsset {
                file_id: plot.clone(),
                contents: b"\x89PNG\r\n\x1a\nreplaced\0".to_vec(),
            },
            "Ada",
        )
        .unwrap();
    assert!(replaced > base);
    assert_eq!(
        fs::read(project.path().join("figures/plot.png")).unwrap(),
        b"\x89PNG\r\n\x1a\nreplaced\0"
    );
    assert_eq!(history.revision(replaced).unwrap().event_type, "asset");

    let invalid_text = history
        .apply_tree_change(
            replaced,
            TreeChange::ReplaceAsset {
                file_id: root,
                contents: b"\xff\xfeinvalid".to_vec(),
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(invalid_text.kind(), io::ErrorKind::InvalidInput);

    let oversized = vec![0_u8; usize::try_from(MAX_ASSET_BYTES).unwrap() + 1];
    let too_large = history
        .apply_tree_change(
            replaced,
            TreeChange::ReplaceAsset {
                file_id: plot.clone(),
                contents: oversized,
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(too_large.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        fs::read(project.path().join("figures/plot.png")).unwrap(),
        b"\x89PNG\r\n\x1a\nreplaced\0"
    );

    let prior = history.restore(base, "Ada").unwrap();
    assert_eq!(
        fs::read(project.path().join("figures/plot.png")).unwrap(),
        b"\x89PNG\r\n\x1a\n\0binary"
    );
    assert_eq!(
        history
            .read_object(
                &history
                    .revision(prior)
                    .unwrap()
                    .files
                    .iter()
                    .find(|file| file.path == "figures/plot.png")
                    .unwrap()
                    .object
            )
            .unwrap(),
        b"\x89PNG\r\n\x1a\n\0binary"
    );
}

#[test]
fn corrupt_recorded_objects_block_tree_changes_and_preserve_the_working_tree() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Root\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let object = history.revision(base).unwrap().files[0].object.clone();
    fs::write(
        project.path().join(".openlatex/objects").join(&object),
        b"Corrupt",
    )
    .unwrap();
    let error = history
        .apply_tree_change(
            base,
            TreeChange::CreateFile {
                path: "notes.tex".into(),
                contents: text("Notes\n"),
                mode: 0o644,
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Root\n"
    );
    assert!(!project.path().join("notes.tex").exists());
    assert_eq!(history.latest_revision().unwrap().unwrap().number, base);
}

#[test]
fn a_stale_base_cannot_overwrite_newer_recorded_work() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Root\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let created = history
        .apply_tree_change(
            base,
            TreeChange::CreateFile {
                path: "notes.tex".into(),
                contents: text("Notes\n"),
                mode: 0o644,
            },
            "Ada",
        )
        .unwrap();
    let stale = history
        .apply_tree_change(
            base,
            TreeChange::Delete {
                file_or_directory_id: "00112233445566778899aabbccddeeff".into(),
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(stale.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(history.latest_revision().unwrap().unwrap().number, created);
    assert!(project.path().join("notes.tex").is_file());
}

#[test]
fn a_folder_cannot_be_created_without_its_parent_or_over_a_file() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Root\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let base = history.capture(&settings(), "Ada", None).unwrap();
    let missing_parent = history
        .apply_tree_change(
            base,
            TreeChange::CreateDirectory {
                path: "missing/nested".into(),
                mode: 0o755,
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(missing_parent.kind(), io::ErrorKind::NotFound);
    let over_file = history
        .apply_tree_change(
            base,
            TreeChange::CreateDirectory {
                path: "main.tex/nested".into(),
                mode: 0o755,
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(over_file.kind(), io::ErrorKind::NotFound);
    let reserved = history
        .apply_tree_change(
            base,
            TreeChange::CreateDirectory {
                path: ".openlatex/staging".into(),
                mode: 0o755,
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(reserved.kind(), io::ErrorKind::InvalidData);
    let absolute = history
        .apply_tree_change(
            base,
            TreeChange::CreateFile {
                path: "/tmp/escape.tex".into(),
                contents: text("Escape\n"),
                mode: 0o644,
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(absolute.kind(), io::ErrorKind::InvalidData);
    let permission_escalation = history
        .apply_tree_change(
            base,
            TreeChange::CreateFile {
                path: "notes.tex".into(),
                contents: text("Notes\n"),
                mode: 0o4644,
            },
            "Ada",
        )
        .unwrap_err();
    assert_eq!(permission_escalation.kind(), io::ErrorKind::InvalidData);
    assert_eq!(history.latest_revision().unwrap().unwrap().number, base);
    assert!(!project.path().join("notes.tex").exists());
}
