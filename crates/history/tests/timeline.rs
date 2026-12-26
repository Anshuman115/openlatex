#![cfg(unix)]

use openlatex_history::{
    CheckpointFile, FlushReason, History, MAX_TIMELINE_LIMIT, ProjectSettings, Revision,
    SnapshotFile, TimelineQuery,
};
use std::{fs, io::ErrorKind, os::unix::fs::PermissionsExt};
use tempfile::tempdir;

fn settings(runtime: &str) -> ProjectSettings {
    ProjectSettings {
        root_file: "main.tex".into(),
        engine: "pdflatex".into(),
        runtime: runtime.into(),
    }
}

fn query(limit: u32) -> TimelineQuery {
    TimelineQuery {
        limit,
        cursor: None,
        actor: None,
        event_type: None,
        label: None,
        file_id: None,
    }
}

fn numbers(history: &History, request: TimelineQuery) -> Vec<i64> {
    history
        .timeline(&request)
        .unwrap()
        .entries
        .iter()
        .map(|entry| entry.number)
        .collect()
}

fn file_at<'a>(revision: &'a Revision, path: &str) -> &'a SnapshotFile {
    revision
        .files
        .iter()
        .find(|file| file.path == path)
        .unwrap()
}

fn directory_mode(revision: &Revision, path: &str) -> u32 {
    revision
        .directories
        .iter()
        .find(|directory| directory.path == path)
        .unwrap()
        .mode
}

#[test]
fn timeline_filters_by_actor_event_type_label_and_file_identity() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("main.tex"), b"Original").unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Chapter").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let first = history
        .capture(&settings("runtime-a"), "Ada", Some("Draft one"))
        .unwrap();
    let main = history
        .revision(first)
        .unwrap()
        .files
        .into_iter()
        .find(|file| file.path == "main.tex")
        .unwrap();
    let second = history
        .checkpoint_files(
            first,
            &[CheckpointFile {
                file_id: &main.id,
                contents: b"Accepted",
            }],
            "Grace",
            FlushReason::Save,
        )
        .unwrap();
    let restored = history.restore(first, "Lin").unwrap();
    assert_eq!(restored, second + 2);
    fs::write(project.path().join("notes.tex"), b"Notes").unwrap();
    let fourth = history
        .capture(&settings("runtime-a"), "Ada", Some("100% complete"))
        .unwrap();
    assert_eq!(fourth, restored + 1);
    let notes = history
        .revision(fourth)
        .unwrap()
        .files
        .into_iter()
        .find(|file| file.path == "notes.tex")
        .unwrap();
    assert_eq!(history.revision(second).unwrap().event_type, "save");
    assert_eq!(history.revision(restored).unwrap().event_type, "restore");
    assert_eq!(
        history.revision(restored).unwrap().label.as_deref(),
        Some("Restore")
    );
    assert_eq!(
        history.revision(restored - 1).unwrap().label.as_deref(),
        Some("Before restore")
    );

    let mut request = query(MAX_TIMELINE_LIMIT);
    request.actor = Some("Ada".into());
    assert_eq!(numbers(&history, request), vec![fourth, first]);
    let mut request = query(MAX_TIMELINE_LIMIT);
    request.actor = Some("Grace".into());
    assert_eq!(numbers(&history, request), vec![second]);
    let mut request = query(MAX_TIMELINE_LIMIT);
    request.actor = Some("Lin".into());
    assert_eq!(numbers(&history, request), vec![restored, restored - 1]);
    let mut request = query(MAX_TIMELINE_LIMIT);
    request.actor = Some("Nobody".into());
    assert!(numbers(&history, request).is_empty());

    let mut request = query(MAX_TIMELINE_LIMIT);
    request.event_type = Some("save".into());
    assert_eq!(numbers(&history, request), vec![second]);
    let mut request = query(MAX_TIMELINE_LIMIT);
    request.event_type = Some("restore".into());
    assert_eq!(numbers(&history, request), vec![restored]);
    let mut request = query(MAX_TIMELINE_LIMIT);
    request.event_type = Some("snapshot".into());
    assert_eq!(
        numbers(&history, request),
        vec![fourth, restored - 1, first]
    );

    let mut request = query(MAX_TIMELINE_LIMIT);
    request.label = Some("draft".into());
    assert_eq!(numbers(&history, request), vec![first]);
    let mut request = query(MAX_TIMELINE_LIMIT);
    request.label = Some("restore".into());
    assert_eq!(numbers(&history, request), vec![restored, restored - 1]);
    let mut request = query(MAX_TIMELINE_LIMIT);
    request.label = Some("%".into());
    assert_eq!(numbers(&history, request), vec![fourth]);
    let mut request = query(MAX_TIMELINE_LIMIT);
    request.label = Some("100% complete".into());
    assert_eq!(numbers(&history, request), vec![fourth]);
    let mut request = query(MAX_TIMELINE_LIMIT);
    request.label = Some("' OR 1=1 --".into());
    assert!(numbers(&history, request).is_empty());

    let mut request = query(MAX_TIMELINE_LIMIT);
    request.file_id = Some(notes.id.clone());
    assert_eq!(numbers(&history, request), vec![fourth]);
    let mut request = query(MAX_TIMELINE_LIMIT);
    request.file_id = Some(main.id.clone());
    assert_eq!(
        numbers(&history, request),
        vec![fourth, restored, restored - 1, second, first]
    );
    let mut request = query(MAX_TIMELINE_LIMIT);
    request.file_id = Some("0".repeat(32));
    assert!(numbers(&history, request).is_empty());

    let mut request = query(MAX_TIMELINE_LIMIT);
    request.actor = Some(String::new());
    assert_eq!(
        history.timeline(&request).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    let mut request = query(MAX_TIMELINE_LIMIT);
    request.event_type = Some("rewound".into());
    assert_eq!(
        history.timeline(&request).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    let mut request = query(MAX_TIMELINE_LIMIT);
    request.file_id = Some("main.tex".into());
    assert_eq!(
        history.timeline(&request).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );

    assert_eq!(history.latest_revision().unwrap().unwrap().number, fourth);
    assert_eq!(history.revision(second).unwrap().number, second);
    assert!(history.restore(first, "Ada").unwrap() > fourth);
}

#[test]
fn timeline_cursor_pages_are_bounded_and_never_overlap() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Version").unwrap();
    let mut history = History::create(project.path()).unwrap();
    for _ in 0..7 {
        history
            .capture(&settings("runtime-a"), "Ada", None)
            .unwrap();
    }
    for _ in 0..2 {
        history
            .capture(&settings("runtime-a"), "Grace", None)
            .unwrap();
    }

    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let mut request = query(3);
        request.cursor = cursor;
        let page = history.timeline(&request).unwrap();
        assert!(page.entries.len() <= 3);
        for pair in page.entries.windows(2) {
            assert!(pair[0].number > pair[1].number);
        }
        for entry in &page.entries {
            assert!(!seen.contains(&entry.number));
            seen.push(entry.number);
        }
        match page.next_cursor {
            Some(next) => {
                assert_eq!(Some(next), page.entries.last().map(|entry| entry.number));
                cursor = Some(next);
            }
            None => break,
        }
    }
    assert_eq!(seen, vec![9, 8, 7, 6, 5, 4, 3, 2, 1]);

    let mut seen = Vec::new();
    let mut cursor = None;
    loop {
        let mut request = query(2);
        request.actor = Some("Ada".into());
        request.cursor = cursor;
        let page = history.timeline(&request).unwrap();
        assert!(page.entries.len() <= 2);
        for entry in &page.entries {
            assert!(!seen.contains(&entry.number));
            seen.push(entry.number);
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(seen, vec![7, 6, 5, 4, 3, 2, 1]);

    let mut request = query(3);
    request.cursor = Some(7);
    assert_eq!(numbers(&history, request), vec![6, 5, 4]);

    for limit in [0, MAX_TIMELINE_LIMIT + 1] {
        assert_eq!(
            history.timeline(&query(limit)).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }
    assert!(history.timeline(&query(MAX_TIMELINE_LIMIT)).is_ok());
    let mut request = query(10);
    request.cursor = Some(0);
    assert_eq!(
        history.timeline(&request).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
}

#[test]
fn comparison_reports_file_directory_and_settings_changes_by_stable_identity() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("main.tex"), b"One").unwrap();
    fs::write(project.path().join("keep.tex"), b"Keep").unwrap();
    fs::write(project.path().join("asset.bin"), b"\0\x01\x02").unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Chapter").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let before = history
        .capture(&settings("runtime-a"), "Ada", None)
        .unwrap();
    let original = history.revision(before).unwrap();
    let main_id = file_at(&original, "main.tex").id.clone();
    let keep_id = file_at(&original, "keep.tex").id.clone();
    let asset = file_at(&original, "asset.bin").clone();
    let main_mode = if file_at(&original, "main.tex").mode == 0o640 {
        0o600
    } else {
        0o640
    };
    let chapters_mode = if directory_mode(&original, "chapters") == 0o750 {
        0o700
    } else {
        0o750
    };
    fs::set_permissions(
        project.path().join("main.tex"),
        fs::Permissions::from_mode(main_mode),
    )
    .unwrap();
    fs::write(project.path().join("keep.tex"), b"Keep changed").unwrap();
    fs::remove_file(project.path().join("asset.bin")).unwrap();
    fs::write(project.path().join("new.tex"), b"New").unwrap();
    fs::create_dir(project.path().join("appendix")).unwrap();
    fs::set_permissions(
        project.path().join("chapters"),
        fs::Permissions::from_mode(chapters_mode),
    )
    .unwrap();
    let after = history
        .capture(&settings("runtime-b"), "Ada", None)
        .unwrap();
    let comparison = history.compare_revisions(before, after).unwrap();
    assert_eq!(comparison.from, before);
    assert_eq!(comparison.to, after);
    let paths: Vec<&str> = comparison
        .files
        .iter()
        .map(|change| {
            change
                .after
                .as_ref()
                .or(change.before.as_ref())
                .unwrap()
                .path
                .as_str()
        })
        .collect();
    assert_eq!(paths, ["asset.bin", "keep.tex", "main.tex", "new.tex"]);

    let removed = &comparison.files[0];
    assert_eq!(removed.id, asset.id);
    assert!(removed.after.is_none());
    assert!(!removed.renamed && !removed.content_changed && !removed.mode_changed);
    let removed_before = removed.before.as_ref().unwrap();
    assert_eq!(removed_before.object, asset.object);
    assert_eq!(removed_before.size, 3);
    assert_eq!(removed_before.mode, asset.mode);

    let changed = &comparison.files[1];
    assert_eq!(changed.id, keep_id);
    assert!(changed.content_changed);
    assert!(!changed.renamed && !changed.mode_changed);
    assert_eq!(changed.before.as_ref().unwrap().size, 4);
    assert_eq!(changed.after.as_ref().unwrap().size, 12);
    assert_eq!(
        changed.before.as_ref().unwrap().object,
        file_at(&original, "keep.tex").object
    );
    assert_ne!(
        changed.before.as_ref().unwrap().object,
        changed.after.as_ref().unwrap().object
    );

    let mode_changed = &comparison.files[2];
    assert_eq!(mode_changed.id, main_id);
    assert!(mode_changed.mode_changed);
    assert!(!mode_changed.content_changed && !mode_changed.renamed);
    assert_eq!(
        mode_changed.before.as_ref().unwrap().object,
        file_at(&original, "main.tex").object
    );
    assert_eq!(mode_changed.after.as_ref().unwrap().size, 3);

    let added = &comparison.files[3];
    assert!(added.before.is_none());
    assert_eq!(added.after.as_ref().unwrap().path, "new.tex");
    assert_eq!(added.after.as_ref().unwrap().size, 3);

    let directories: Vec<&str> = comparison
        .directories
        .iter()
        .map(|change| {
            change
                .after
                .as_ref()
                .or(change.before.as_ref())
                .unwrap()
                .path
                .as_str()
        })
        .collect();
    assert_eq!(directories, ["appendix", "chapters"]);
    assert!(comparison.directories[0].before.is_none());
    assert!(!comparison.directories[0].renamed);
    assert!(comparison.directories[1].mode_changed);
    assert!(!comparison.directories[1].renamed);

    let settings_change = comparison.settings.as_ref().unwrap();
    assert_eq!(settings_change.before.runtime, "runtime-a");
    assert_eq!(settings_change.after.runtime, "runtime-b");
    assert_eq!(
        settings_change.before.root_file,
        settings_change.after.root_file
    );

    let unchanged = history.compare_revisions(after, after).unwrap();
    assert!(unchanged.files.is_empty());
    assert!(unchanged.directories.is_empty());
    assert!(unchanged.settings.is_none());
}

#[test]
fn comparison_does_not_guess_identity_for_external_renames() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Root").unwrap();
    fs::write(project.path().join("keep.tex"), b"Keep").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let before = history
        .capture(&settings("runtime-a"), "Ada", None)
        .unwrap();
    let keep_id = file_at(&history.revision(before).unwrap(), "keep.tex")
        .id
        .clone();
    fs::rename(
        project.path().join("keep.tex"),
        project.path().join("renamed.tex"),
    )
    .unwrap();
    let after = history
        .capture(&settings("runtime-a"), "Ada", None)
        .unwrap();
    let comparison = history.compare_revisions(before, after).unwrap();
    assert_eq!(comparison.files.len(), 2);
    let removed = &comparison.files[0];
    assert_eq!(removed.before.as_ref().unwrap().path, "keep.tex");
    assert!(removed.after.is_none());
    assert_eq!(removed.id, keep_id);
    assert!(!removed.renamed);
    let added = &comparison.files[1];
    assert_eq!(added.after.as_ref().unwrap().path, "renamed.tex");
    assert!(added.before.is_none());
    assert_ne!(added.id, keep_id);
    assert!(!added.renamed && !added.content_changed && !added.mode_changed);
}

#[test]
fn historical_browsing_returns_deleted_and_changed_files_without_touching_sources() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("main.tex"), b"Version one").unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Chapter one").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let first = history
        .capture(&settings("runtime-a"), "Ada", None)
        .unwrap();
    let original = history.revision(first).unwrap();
    let main_id = file_at(&original, "main.tex").id.clone();
    let intro = file_at(&original, "chapters/intro.tex").clone();
    fs::write(project.path().join("main.tex"), b"Version two").unwrap();
    fs::remove_file(project.path().join("chapters/intro.tex")).unwrap();
    let second = history
        .capture(&settings("runtime-a"), "Ada", None)
        .unwrap();

    let intro_history = history.file_history(&intro.id).unwrap();
    assert_eq!(intro_history.len(), 1);
    assert_eq!(intro_history[0].revision, first);
    assert_eq!(intro_history[0].path, "chapters/intro.tex");
    assert_eq!(intro_history[0].object, intro.object);
    let (file, bytes) = history.read_file_version(first, &intro.id).unwrap();
    assert_eq!(file.path, "chapters/intro.tex");
    assert_eq!(bytes, b"Chapter one");
    assert_eq!(
        history
            .read_file_version(second, &intro.id)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );

    let main_history = history.file_history(&main_id).unwrap();
    assert_eq!(
        main_history
            .iter()
            .map(|file| file.revision)
            .collect::<Vec<_>>(),
        vec![second, first]
    );
    let second_revision = history.revision(second).unwrap();
    assert_eq!(
        main_history[0].object,
        file_at(&second_revision, "main.tex").object
    );
    assert_eq!(
        history.read_file_version(first, &main_id).unwrap().1,
        b"Version one"
    );
    assert_eq!(
        history.read_file_version(second, &main_id).unwrap().1,
        b"Version two"
    );

    assert_eq!(
        history.file_history("main.tex").unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert!(history.file_history(&"0".repeat(32)).unwrap().is_empty());

    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Version two"
    );
    assert!(!project.path().join("chapters/intro.tex").exists());
}

#[test]
fn corrupt_objects_are_rejected_by_historical_reads_and_comparisons() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"One").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let first = history
        .capture(&settings("runtime-a"), "Ada", None)
        .unwrap();
    let main = history.revision(first).unwrap().files.remove(0);
    fs::write(
        project.path().join(".openlatex/objects").join(&main.object),
        b"Corrupt",
    )
    .unwrap();
    assert_eq!(
        history
            .read_file_version(first, &main.id)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(history.file_history(&main.id).unwrap().len(), 1);
    fs::write(project.path().join("main.tex"), b"Two").unwrap();
    let second = history
        .capture(&settings("runtime-a"), "Ada", None)
        .unwrap();
    assert_eq!(
        history.compare_revisions(first, second).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(
        history.read_file_version(second, &main.id).unwrap().1,
        b"Two"
    );
    assert_eq!(fs::read(project.path().join("main.tex")).unwrap(), b"Two");
}

#[test]
fn named_checkpoints_list_labels_without_mutating_history() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Original").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let first = history
        .capture(&settings("runtime-a"), "Ada", Some("Draft"))
        .unwrap();
    let main = history.revision(first).unwrap().files.remove(0);
    let second = history
        .checkpoint_files(
            first,
            &[CheckpointFile {
                file_id: &main.id,
                contents: b"Accepted",
            }],
            "Grace",
            FlushReason::Save,
        )
        .unwrap();
    let restored = history.restore(first, "Lin").unwrap();
    let checkpoints = history.named_checkpoints().unwrap();
    assert_eq!(
        checkpoints
            .iter()
            .map(|checkpoint| (
                checkpoint.number,
                checkpoint.label.as_str(),
                checkpoint.actor.as_str(),
                checkpoint.event_type.as_str()
            ))
            .collect::<Vec<_>>(),
        vec![
            (restored, "Restore", "Lin", "restore"),
            (restored - 1, "Before restore", "Lin", "snapshot"),
            (first, "Draft", "Ada", "snapshot"),
        ]
    );
    assert_eq!(history.named_checkpoints().unwrap(), checkpoints);
    assert_eq!(history.revision(second).unwrap().label, None);
    assert_eq!(history.latest_revision().unwrap().unwrap().number, restored);
}

#[test]
fn history_records_serialize_with_camel_case_field_names() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"One").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let first = history
        .capture(&settings("runtime-a"), "Ada", None)
        .unwrap();
    fs::write(project.path().join("main.tex"), b"Two").unwrap();
    let second = history
        .capture(&settings("runtime-b"), "Ada", Some("Named"))
        .unwrap();

    let page = history.timeline(&query(MAX_TIMELINE_LIMIT)).unwrap();
    let json = serde_json::to_value(&page).unwrap();
    let entry = &json["entries"][0];
    assert_eq!(entry["eventType"], "snapshot");
    assert_eq!(entry["label"], "Named");
    assert!(entry["createdMillis"].is_i64());
    assert!(json["nextCursor"].is_null());

    let comparison = history.compare_revisions(first, second).unwrap();
    let json = serde_json::to_value(&comparison).unwrap();
    assert_eq!(json["from"], first);
    assert_eq!(json["to"], second);
    assert_eq!(json["settings"]["before"]["rootFile"], "main.tex");
    assert_eq!(json["settings"]["after"]["engine"], "pdflatex");
    assert_eq!(json["files"][0]["contentChanged"].as_bool(), Some(true));
    assert_eq!(
        json["files"][0]["before"]["object"].as_str().unwrap().len(),
        64
    );
    assert!(json["files"][0]["after"]["size"].is_u64());
    assert!(json["directories"].is_array());
}
