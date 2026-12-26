use super::*;
use std::io::Write;

fn request() -> Request {
    Request {
        schema_version: 1,
        build_id: "build-1".into(),
        runtime_id: "runtime-1".into(),
        engine: Engine::Pdflatex,
        root: "main.tex".into(),
        files: vec![InputFile {
            path: "main.tex".into(),
            size: 3,
            sha256: hex_digest(b"abc"),
        }],
    }
}

#[test]
fn rejects_ambiguous_and_private_source_paths() {
    for path in [
        "../main.tex",
        "/main.tex",
        "a//main.tex",
        "./main.tex",
        "a/../main.tex",
        ".openlatex/history",
        ".git/config",
        "a/.env",
        "a\\main.tex",
        "-main.tex",
        "a:main.tex",
        "a/latexmkrc",
        "a/.latexmkrc",
    ] {
        assert!(validate_relative(path).is_err(), "accepted {path}");
    }
    assert!(validate_relative("chapters/研究.tex").is_ok());
}

#[test]
fn snapshot_checks_digest_before_making_any_compiler_input_available() {
    let source = tempfile::tempdir().unwrap();
    let job = tempfile::tempdir().unwrap();
    fs::write(source.path().join("main.tex"), b"abd").unwrap();
    assert!(stage(source.path(), job.path(), &request()).is_err());
}

#[test]
fn snapshot_copies_bytes_without_preserving_permissions_or_links() {
    let source = tempfile::tempdir().unwrap();
    let job = tempfile::tempdir().unwrap();
    fs::write(source.path().join("main.tex"), b"abc").unwrap();
    stage(source.path(), job.path(), &request()).unwrap();
    fs::write(source.path().join("main.tex"), b"changed").unwrap();
    assert_eq!(fs::read(job.path().join("input/main.tex")).unwrap(), b"abc");
}

#[cfg(unix)]
#[test]
fn refuses_source_symlinks_and_unlisted_files() {
    let source = tempfile::tempdir().unwrap();
    let job = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("/etc/passwd", source.path().join("main.tex")).unwrap();
    assert!(stage(source.path(), job.path(), &request()).is_err());
    fs::remove_file(source.path().join("main.tex")).unwrap();
    fs::write(source.path().join("main.tex"), b"abc").unwrap();
    fs::write(source.path().join("secret"), b"not part of this revision").unwrap();
    assert!(stage(source.path(), job.path(), &request()).is_err());
}

#[test]
fn duplicate_paths_and_manifest_size_overflow_fail_closed() {
    let mut value = request();
    value.files.push(value.files[0].clone());
    assert!(value.validate().is_err());
    value.files.truncate(1);
    value.files[0].size = u64::MAX;
    assert!(value.validate().is_err());
}

#[test]
fn bounded_log_drains_excess_bytes_and_reports_truncation() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("log");
    let mut file = File::create(&path).unwrap();
    file.write_all(&vec![b'x'; MAX_LOG_BYTES + 7]).unwrap();
    drop(file);
    let (log, truncated) = read_log(&path).unwrap();
    assert_eq!(log.len(), MAX_LOG_BYTES);
    assert!(truncated);
}

#[test]
fn cancellation_prevents_snapshot_copy_and_remains_effective_for_hashing() {
    let source = tempfile::tempdir().unwrap();
    let job = tempfile::tempdir().unwrap();
    fs::write(source.path().join("main.tex"), b"abc").unwrap();
    let worker = Worker::new();
    worker.cancel();
    let failure = stage_cancellable(
        source.path(),
        job.path(),
        &request(),
        Some(&worker.cancelled),
    )
    .unwrap_err();
    assert_eq!(failure.code, "cancelled");
    assert!(!job.path().join("input").exists());
    let failure = digest_cancellable(
        File::open(source.path().join("main.tex")).unwrap(),
        3,
        Some(&worker.cancelled),
    )
    .unwrap_err();
    assert_eq!(failure.code, "cancelled");
}

#[test]
fn strict_protocol_rejects_arbitrary_binary_and_shell_configuration() {
    let mut value = serde_json::to_value(request()).unwrap();
    value["binary"] = serde_json::json!("/bin/sh");
    assert!(serde_json::from_value::<Request>(value).is_err());
}

#[test]
fn recorder_rejects_reads_outside_job_and_owned_runtime() {
    let job = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    fs::write(
        job.path().join("main.fls"),
        b"INPUT /etc/passwd\nOUTPUT main.pdf\n",
    )
    .unwrap();
    assert!(validate_recorder(job.path(), runtime.path(), &job.path().join("main.fls")).is_err());
}

#[cfg(unix)]
#[test]
fn output_collection_rejects_links_instead_of_following_them() {
    let job = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink("/etc/passwd", job.path().join("main.pdf")).unwrap();
    assert!(read_artifact(job.path(), "main.pdf", "application/pdf").is_err());
}

#[test]
fn recorder_accepts_only_existing_job_outputs_and_snapshot_inputs() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let job = fs::canonicalize(directory.path()).unwrap();
    let runtime = fs::canonicalize(runtime.path()).unwrap();
    fs::create_dir(job.join("input")).unwrap();
    fs::create_dir(job.join("output")).unwrap();
    fs::write(job.join("input/main.tex"), b"abc").unwrap();
    fs::write(job.join("output/main.pdf"), b"%PDF-1.7").unwrap();
    fs::write(
        job.join("output/main.fls"),
        b"INPUT ./main.tex\nOUTPUT ../output/main.pdf\n",
    )
    .unwrap();
    validate_recorder(&job, &runtime, &job.join("output/main.fls")).unwrap();
}

#[test]
fn tex_metacharacters_in_root_cannot_be_interpreted_as_engine_input() {
    for root in [
        "main^^5cinput.tex",
        "main%comment.tex",
        "main\".tex",
        "main{file}.tex",
    ] {
        let mut value = request();
        value.root = root.into();
        value.files[0].path = root.into();
        assert_eq!(value.validate().unwrap_err().code, "invalidRoot");
    }
}

#[test]
fn a_taken_artifact_outlives_worker_cleanup_and_is_not_returned_twice() {
    let worker = ffi::ol_worker_create();
    let expected = b"%PDF-1.7\nRetained artifact bytes";
    unsafe { &*worker }
        .artifacts
        .lock()
        .unwrap()
        .push(expected.to_vec());
    let taken = unsafe { ffi::ol_worker_artifact_take(worker, 0) };
    let repeated = unsafe { ffi::ol_worker_artifact_take(worker, 0) };
    assert_eq!(repeated.length, 0);
    unsafe {
        ffi::ol_worker_buffer_free(repeated);
        ffi::ol_worker_destroy(worker);
        assert_eq!(
            std::slice::from_raw_parts(taken.data, taken.length),
            expected
        );
        ffi::ol_worker_buffer_free(taken);
    }
}
