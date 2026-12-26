use super::{EditingSession, FlushReason, History, ProjectSettings};
use std::{fs, io, path::Path, process::Command, time::Duration};
use tempfile::tempdir;

const ACCEPTED: &str = "Accepted café\r\n";
const BOUNDARIES: &[&str] = &[
    "checkpoint.object-synced",
    "checkpoint.objects-synced",
    "checkpoint.before-commit",
    "checkpoint.intent-committed",
    "checkpoint.after-materialize",
];

fn prepare(root: &Path) {
    fs::write(root.join("main.tex"), b"Original").unwrap();
    let mut history = History::create(root).unwrap();
    let settings = ProjectSettings {
        root_file: "main.tex".into(),
        engine: "pdflatex".into(),
        runtime: "save-fault-fixture".into(),
    };
    history.capture(&settings, "Ada", None).unwrap();
}

fn child(root: &Path, boundary: &str, mode: &str) -> std::process::ExitStatus {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "session_fault_tests::checkpoint_child",
            "--nocapture",
        ])
        .env("OPENLATEX_FAULT_PROJECT", root)
        .env("OPENLATEX_FAULT_BOUNDARY", boundary)
        .env("OPENLATEX_FAULT_MODE", mode)
        .output()
        .unwrap();
    if output.status.success() || output.status.code() == Some(101) {
        eprintln!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    output.status
}

#[test]
#[ignore]
fn checkpoint_child() {
    let root = std::env::var_os("OPENLATEX_FAULT_PROJECT").expect("requires isolated parent");
    let history = History::open(Path::new(&root)).unwrap();
    let session: EditingSession =
        super::session::start_session(history, "Save actor".into(), Duration::from_secs(3600))
            .unwrap();
    let id = session.files().unwrap().remove(0).id;
    let accepted = session.edit(&id, 0, 0..8, ACCEPTED).unwrap();
    match session.flush(FlushReason::Save) {
        Err(error) => {
            assert_eq!(
                error.kind(),
                io::ErrorKind::StorageFull,
                "wrong save failure: {error}"
            );
            let state = session.state().unwrap();
            assert_eq!(state.accepted_revision, accepted);
            assert_eq!(state.durable_revision, 0);
            assert!(!state.saving);
            assert!(!state.is_saved());
            assert_eq!(session.read_file(&id).unwrap(), ACCEPTED);
            std::process::exit(78);
        }
        Ok(_) => {
            assert_eq!(std::env::var("OPENLATEX_FAULT_MODE").as_deref(), Ok("ack"));
            assert!(session.state().unwrap().is_saved());
            #[cfg(unix)]
            unsafe {
                libc::kill(libc::getpid(), libc::SIGKILL);
            }
            panic!("acknowledged-save kill did not terminate the child");
        }
    }
}

fn verify_reopened(root: &Path, boundary: &str) {
    let history = History::open(root).unwrap();
    let original = history.revision(1).unwrap();
    assert_eq!(
        history.read_object(&original.files[0].object).unwrap(),
        b"Original"
    );
    let latest = history.latest_revision().unwrap().unwrap();
    for file in &latest.files {
        history.open_verified_object(&file.object).unwrap();
    }
    let expected = if matches!(
        boundary,
        "checkpoint.intent-committed" | "checkpoint.after-materialize" | "ack"
    ) {
        ACCEPTED.as_bytes()
    } else {
        b"Original"
    };
    assert_eq!(fs::read(root.join("main.tex")).unwrap(), expected);
    assert_eq!(
        history.read_object(&latest.files[0].object).unwrap(),
        expected
    );
}

#[cfg(unix)]
#[test]
fn a_killed_checkpoint_never_leaves_an_acknowledged_revision_with_missing_content() {
    use std::os::unix::process::ExitStatusExt;
    for boundary in BOUNDARIES {
        let project = tempdir().unwrap();
        prepare(project.path());
        assert_eq!(
            child(project.path(), boundary, "kill").signal(),
            Some(libc::SIGKILL),
            "unexercised checkpoint boundary: {boundary}"
        );
        verify_reopened(project.path(), boundary);
    }
}

#[test]
fn storage_full_never_reports_saved_or_discards_the_accepted_buffer() {
    for boundary in BOUNDARIES {
        let project = tempdir().unwrap();
        prepare(project.path());
        assert_eq!(
            child(project.path(), boundary, "full").code(),
            Some(78),
            "unexercised storage failure: {boundary}"
        );
        verify_reopened(project.path(), boundary);
    }
}

#[cfg(unix)]
#[test]
fn immediate_process_termination_after_a_durable_acknowledgment_preserves_the_edit() {
    use std::os::unix::process::ExitStatusExt;
    let project = tempdir().unwrap();
    prepare(project.path());
    assert_eq!(
        child(project.path(), "ack", "ack").signal(),
        Some(libc::SIGKILL)
    );
    verify_reopened(project.path(), "ack");
}

fn wait_visible(session: &EditingSession, revision: u64) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while session.state().unwrap().visible_revision < revision {
        assert!(
            std::time::Instant::now() < deadline,
            "queued edit did not become visible"
        );
        std::thread::yield_now();
    }
}

#[test]
#[ignore]
fn queued_rejection_child() {
    let root = std::env::var_os("OPENLATEX_FAULT_PROJECT").expect("requires isolated parent");
    let history = History::open(Path::new(&root)).unwrap();
    let session =
        super::session::start_session(history, "Queue actor".into(), Duration::from_secs(3600))
            .unwrap();
    let id = session.files().unwrap().remove(0).id;
    let accepted = session.edit(&id, 0, 0..8, ACCEPTED).unwrap();
    let (entered, release) = super::fault_tests::pause_next_boundary();
    let saving_session = session.clone();
    let saving = std::thread::spawn(move || saving_session.flush(FlushReason::Save));
    entered.recv_timeout(Duration::from_secs(10)).unwrap();

    let second_session = session.clone();
    let second_id = id.clone();
    let second = std::thread::spawn(move || {
        second_session.edit(
            &second_id,
            accepted,
            0..ACCEPTED.encode_utf16().count(),
            "Second",
        )
    });
    wait_visible(&session, accepted + 1);
    let third_session = session.clone();
    let third_id = id.clone();
    let third =
        std::thread::spawn(move || third_session.edit(&third_id, accepted, 0..0, "Stale prefix"));
    wait_visible(&session, accepted + 2);
    let fourth_session = session.clone();
    let fourth_id = id.clone();
    let fourth = std::thread::spawn(move || {
        fourth_session.edit(&fourth_id, accepted + 1, 0..0, "Must not apply")
    });
    wait_visible(&session, accepted + 3);
    release.send(()).unwrap();
    assert!(saving.join().unwrap().is_err());
    let second_accepted = second.join().unwrap().unwrap();
    assert!(third.join().unwrap().is_err());
    assert!(fourth.join().unwrap().is_err());
    assert_eq!(session.read_file(&id).unwrap(), "Second");
    assert!(!session.state().unwrap().is_saved());
    assert!(session.flush(FlushReason::Save).is_err());
    session.reconcile_visible(second_accepted).unwrap();
    session.flush(FlushReason::Save).unwrap();
    assert!(session.state().unwrap().is_saved());
    assert_eq!(
        fs::read_to_string(Path::new(&root).join("main.tex")).unwrap(),
        "Second"
    );
}

#[test]
fn a_rejected_visible_edit_cannot_be_erased_by_older_queued_work() {
    let project = tempdir().unwrap();
    prepare(project.path());
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "session_fault_tests::queued_rejection_child",
            "--nocapture",
        ])
        .env("OPENLATEX_FAULT_PROJECT", project.path())
        .env("OPENLATEX_FAULT_BOUNDARY", "checkpoint.intent-committed")
        .env("OPENLATEX_FAULT_MODE", "pause")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore]
fn competing_writer_child() {
    let root = std::env::var_os("OPENLATEX_FAULT_PROJECT").expect("requires isolated parent");
    match History::open(Path::new(&root)) {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => std::process::exit(78),
        Err(error) => panic!("unexpected competing-writer error: {error}"),
        Ok(mut history) => {
            let base = history.latest_revision().unwrap().unwrap();
            history
                .checkpoint_files(
                    base.number,
                    &[super::CheckpointFile {
                        file_id: &base.files[0].id,
                        contents: b"Unapproved competing write",
                    }],
                    "Other process",
                    FlushReason::Save,
                )
                .unwrap();
        }
    }
}

#[test]
fn another_process_cannot_overwrite_an_owned_project() {
    let project = tempdir().unwrap();
    prepare(project.path());
    let registry = super::SessionRegistry::default();
    let session = registry.open(project.path(), "Ada").unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "session_fault_tests::competing_writer_child",
            "--nocapture",
        ])
        .env("OPENLATEX_FAULT_PROJECT", project.path())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(78),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let id = session.files().unwrap().remove(0).id;
    assert_eq!(session.read_file(&id).unwrap(), "Original");
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Original"
    );
}
