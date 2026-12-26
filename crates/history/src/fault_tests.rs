use super::{History, ProjectSettings};
use std::{fs, io, path::Path, process::Command};
use tempfile::tempdir;

const CAPTURE_BOUNDARIES: &[&str] = &[
    "capture.object-synced",
    "capture.object-published",
    "capture.objects-synced",
    "capture.before-commit",
    "capture.after-commit",
];
const RESTORE_BOUNDARIES: &[&str] = &[
    "restore.before-intent-commit",
    "restore.intent-committed",
    "restore.directories-staged",
    "restore.file-synced",
    "restore.file-swapped",
    "restore.before-quarantine",
    "restore.file-quarantined",
    "restore.file-published",
    "restore.file-deleted",
    "restore.before-ack",
    "restore.after-ack",
];

fn settings() -> ProjectSettings {
    ProjectSettings {
        root_file: "main.tex".into(),
        engine: "pdflatex".into(),
        runtime: "fault-fixture".into(),
    }
}

fn prepare(root: &Path) {
    fs::create_dir(root.join("chapters")).unwrap();
    fs::write(root.join("main.tex"), b"Root A\r\n").unwrap();
    fs::write(root.join("chapters/intro.tex"), b"Chapter A").unwrap();
    let mut history = History::create(root).unwrap();
    assert_eq!(history.capture(&settings(), "Ada", None).unwrap(), 1);
    fs::write(root.join("main.tex"), b"Root B\n").unwrap();
    fs::write(root.join("chapters/intro.tex"), b"Chapter B").unwrap();
    fs::write(root.join("added.bin"), b"Added B\0").unwrap();
    assert_eq!(history.capture(&settings(), "Grace", None).unwrap(), 2);
}

fn child(root: &Path, boundary: &str, mode: &str) -> std::process::ExitStatus {
    Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "fault_tests::transaction_child",
            "--nocapture",
        ])
        .env("OPENLATEX_FAULT_PROJECT", root)
        .env("OPENLATEX_FAULT_BOUNDARY", boundary)
        .env("OPENLATEX_FAULT_MODE", mode)
        .output()
        .map(|output| {
            if output.status.code() != Some(78) && output.status.success() {
                eprintln!("child stdout: {}", String::from_utf8_lossy(&output.stdout));
            }
            output.status
        })
        .unwrap()
}

fn verify_history_objects(history: &History) {
    let mut statement = history
        .database
        .prepare("SELECT number FROM revisions ORDER BY number")
        .unwrap();
    let numbers = statement.query_map([], |row| row.get::<_, i64>(0)).unwrap();
    for number in numbers {
        let revision = history.revision(number.unwrap()).unwrap();
        for file in revision.files {
            history.open_verified_object(&file.object).unwrap();
        }
    }
}

fn verify_recovery(root: &Path, boundary: &str) {
    let history = History::open(root).unwrap();
    verify_history_objects(&history);
    let original = history.revision(1).unwrap();
    let old_root = original
        .files
        .iter()
        .find(|file| file.path == "main.tex")
        .unwrap();
    assert_eq!(
        history.read_object(&old_root.object).unwrap(),
        b"Root A\r\n"
    );
    if RESTORE_BOUNDARIES.contains(&boundary) && boundary != "restore.before-intent-commit" {
        assert_eq!(fs::read(root.join("main.tex")).unwrap(), b"Root A\r\n");
        assert_eq!(
            fs::read(root.join("chapters/intro.tex")).unwrap(),
            b"Chapter A"
        );
        assert!(!root.join("added.bin").exists());
        assert!(
            history
                .revision(3)
                .unwrap()
                .files
                .iter()
                .any(|file| file.path == "added.bin")
        );
    } else {
        assert_eq!(fs::read(root.join("main.tex")).unwrap(), b"Root B\n");
        assert_eq!(
            fs::read(root.join("chapters/intro.tex")).unwrap(),
            b"Chapter B"
        );
        assert_eq!(fs::read(root.join("added.bin")).unwrap(), b"Added B\0");
    }
    for entry in fs::read_dir(root.join("chapters"))
        .unwrap()
        .chain(fs::read_dir(root).unwrap())
    {
        assert!(
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".openlatex-write-")
        );
    }
}

#[test]
#[ignore]
fn transaction_child() {
    let root = std::env::var_os("OPENLATEX_FAULT_PROJECT").expect("requires isolated parent test");
    let boundary = std::env::var("OPENLATEX_FAULT_BOUNDARY").unwrap();
    let mut history = History::open(Path::new(&root)).unwrap();
    let result = if boundary.starts_with("capture.") {
        history.capture(&settings(), "Fault actor", None)
    } else {
        history.restore(1, "Fault actor")
    };
    if let Err(error) = result {
        match error.kind() {
            io::ErrorKind::StorageFull => std::process::exit(78),
            io::ErrorKind::AlreadyExists => std::process::exit(79),
            _ => panic!("Unexpected checkpoint failure: {error}"),
        }
    }
}

#[cfg(unix)]
#[test]
fn killed_processes_reopen_without_missing_references_or_partial_restores() {
    use std::os::unix::process::ExitStatusExt;
    for boundary in CAPTURE_BOUNDARIES.iter().chain(RESTORE_BOUNDARIES.iter()) {
        let project = tempdir().unwrap();
        prepare(project.path());
        let status = child(project.path(), boundary, "kill");
        assert_eq!(
            status.signal(),
            Some(libc::SIGKILL),
            "boundary was not exercised: {boundary}, status {status}"
        );
        verify_recovery(project.path(), boundary);
    }
}

#[test]
fn storage_full_at_each_publication_boundary_keeps_recoverable_history() {
    for boundary in CAPTURE_BOUNDARIES.iter().chain(RESTORE_BOUNDARIES.iter()) {
        let project = tempdir().unwrap();
        prepare(project.path());
        let status = child(project.path(), boundary, "full");
        assert_eq!(
            status.code(),
            Some(78),
            "boundary did not return storage-full: {boundary}, status {status}"
        );
        verify_recovery(project.path(), boundary);
    }
}

#[cfg(unix)]
#[test]
fn external_edits_after_interruption_are_not_overwritten_by_automatic_replay() {
    use std::os::unix::process::ExitStatusExt;
    let project = tempdir().unwrap();
    prepare(project.path());
    assert_eq!(
        child(project.path(), "restore.file-published", "kill").signal(),
        Some(libc::SIGKILL)
    );
    fs::write(project.path().join("main.tex"), b"New external work").unwrap();
    assert!(History::open(project.path()).is_err());
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"New external work"
    );
    fs::write(project.path().join("main.tex"), b"Root B\n").unwrap();
    let history = History::open(project.path()).unwrap();
    verify_history_objects(&history);
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Root A\r\n"
    );
}

pub(super) fn boundary(name: &str) -> io::Result<()> {
    if std::env::var("OPENLATEX_FAULT_MODE").as_deref() == Ok("double-external") {
        let content: Option<&[u8]> = match name {
            "restore.file-synced" => Some(b"External C"),
            "restore.before-rollback" => Some(b"External D"),
            _ => None,
        };
        if let Some(content) = content {
            let root = std::env::var_os("OPENLATEX_FAULT_PROJECT").unwrap();
            fs::write(Path::new(&root).join("main.tex"), content)?;
        }
        return Ok(());
    }
    if std::env::var("OPENLATEX_FAULT_BOUNDARY").as_deref() != Ok(name) {
        return Ok(());
    }
    match std::env::var("OPENLATEX_FAULT_MODE").as_deref() {
        #[cfg(unix)]
        Ok("kill") => {
            unsafe {
                libc::kill(libc::getpid(), libc::SIGKILL);
            }
            panic!("SIGKILL failed");
        }
        Ok("full") => Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "Injected storage-full failure",
        )),
        Ok("external-write") => {
            let root = std::env::var_os("OPENLATEX_FAULT_PROJECT").unwrap();
            let target = if name == "restore.before-delete" || name.contains("quarantine") {
                "added.bin"
            } else {
                "main.tex"
            };
            fs::write(Path::new(&root).join(target), b"External C")?;
            Ok(())
        }
        Ok("pause") => {
            let pause = TEST_PAUSE.lock().unwrap().take();
            if let Some(pause) = pause {
                pause.entered.send(()).map_err(io::Error::other)?;
                pause
                    .released
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .map_err(io::Error::other)?;
            }
            Ok(())
        }
        _ => panic!("Unknown isolated fault mode"),
    }
}

#[test]
fn external_save_during_file_publication_is_preserved_and_reported() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Root A").unwrap();
    let mut history = History::create(project.path()).unwrap();
    history.capture(&settings(), "Ada", None).unwrap();
    fs::write(project.path().join("main.tex"), b"Root B").unwrap();
    history.capture(&settings(), "Ada", None).unwrap();
    drop(history);
    assert_eq!(
        child(project.path(), "restore.file-synced", "external-write").code(),
        Some(79)
    );
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"External C"
    );
}

#[test]
fn external_save_during_file_deletion_is_preserved_and_reported() {
    let project = tempdir().unwrap();
    prepare(project.path());
    assert_eq!(
        child(
            project.path(),
            "restore.before-quarantine",
            "external-write"
        )
        .code(),
        Some(79)
    );
    assert_eq!(
        fs::read(project.path().join("added.bin")).unwrap(),
        b"External C"
    );
}

#[test]
fn repeated_external_saves_during_rollback_remain_recoverable() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Root A").unwrap();
    let mut history = History::create(project.path()).unwrap();
    history.capture(&settings(), "Ada", None).unwrap();
    fs::write(project.path().join("main.tex"), b"Root B").unwrap();
    history.capture(&settings(), "Ada", None).unwrap();
    drop(history);
    assert_eq!(
        child(project.path(), "restore.double-race", "double-external").code(),
        Some(79)
    );
    let surviving_content = || -> Vec<Vec<u8>> {
        let mut content: Vec<Vec<u8>> = fs::read_dir(project.path())
            .unwrap()
            .filter_map(|entry| {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_file() {
                    Some(fs::read(entry.path()).unwrap())
                } else {
                    None
                }
            })
            .collect();
        content.sort_unstable();
        content
    };
    let content = surviving_content();
    assert!(content.iter().any(|bytes| bytes == b"External C"));
    assert!(content.iter().any(|bytes| bytes == b"External D"));
    assert!(History::open(project.path()).is_err());
    assert_eq!(surviving_content(), content);
}

#[cfg(unix)]
#[test]
fn recreated_readonly_directories_finish_recovery_after_a_killed_restore() {
    use std::os::unix::{fs::PermissionsExt, process::ExitStatusExt};
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Root A").unwrap();
    let directory = project.path().join("recovered");
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).unwrap();
    let mut history = History::create(project.path()).unwrap();
    history.capture(&settings(), "Ada", None).unwrap();
    fs::remove_dir(&directory).unwrap();
    fs::write(project.path().join("main.tex"), b"Root B").unwrap();
    history.capture(&settings(), "Ada", None).unwrap();
    drop(history);
    assert_eq!(
        child(project.path(), "restore.directories-staged", "kill").signal(),
        Some(libc::SIGKILL)
    );
    let reopened = History::open(project.path()).unwrap();
    verify_history_objects(&reopened);
    assert_eq!(
        fs::read(project.path().join("main.tex")).unwrap(),
        b"Root A"
    );
    let mode = fs::metadata(&directory).unwrap().permissions().mode() & 0o777;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(mode, 0o555);
}

struct TestPause {
    entered: std::sync::mpsc::SyncSender<()>,
    released: std::sync::mpsc::Receiver<()>,
}

static TEST_PAUSE: std::sync::LazyLock<std::sync::Mutex<Option<TestPause>>> =
    std::sync::LazyLock::new(Default::default);

pub(super) fn pause_next_boundary() -> (
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (entered, entered_receiver) = std::sync::mpsc::sync_channel(1);
    let (release, released) = std::sync::mpsc::sync_channel(1);
    let mut pause = TEST_PAUSE.lock().unwrap();
    assert!(pause.is_none());
    *pause = Some(TestPause { entered, released });
    (entered_receiver, release)
}
