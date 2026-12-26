use openlatex_history::{History, ProjectSettings};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read},
    path::Path,
    sync::atomic::AtomicBool,
};
use tempfile::tempdir;
use zip::{DateTime, ZipArchive};

fn settings() -> ProjectSettings {
    ProjectSettings {
        root_file: "main.tex".into(),
        engine: "pdflatex".into(),
        runtime: "export-fixture".into(),
    }
}

fn read_archive(path: &Path) -> ZipArchive<File> {
    ZipArchive::new(File::open(path).unwrap()).unwrap()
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

fn content(archive: &mut ZipArchive<File>, name: &str) -> Vec<u8> {
    let mut entry = archive.by_name(name).unwrap();
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes).unwrap();
    bytes
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn staging_leftovers(directory: &Path) -> Vec<String> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".openlatex-export-"))
        .collect()
}

fn replace_file_path(project: &Path, revision: i64, from: &str, to: &str) {
    let database = rusqlite::Connection::open(project.join(".openlatex/history.sqlite")).unwrap();
    let updated = database
        .execute(
            "UPDATE files SET path=?1 WHERE revision=?2 AND path=?3",
            rusqlite::params![to, revision, from],
        )
        .unwrap();
    assert_eq!(updated, 1);
}

fn replace_object(project: &Path, revision: i64, path: &str, object: &str) {
    let database = rusqlite::Connection::open(project.join(".openlatex/history.sqlite")).unwrap();
    let updated = database
        .execute(
            "UPDATE files SET object=?1 WHERE revision=?2 AND path=?3",
            rusqlite::params![object, revision, path],
        )
        .unwrap();
    assert_eq!(updated, 1);
}

#[test]
fn known_private_configuration_and_root_build_products_are_omitted() {
    let project = tempdir().unwrap();
    fs::create_dir_all(project.path().join(".ssh")).unwrap();
    fs::create_dir_all(project.path().join(".aws")).unwrap();
    fs::create_dir_all(project.path().join(".config/gcloud")).unwrap();
    fs::create_dir_all(project.path().join("chapters")).unwrap();
    fs::create_dir_all(project.path().join("assets")).unwrap();
    fs::write(
        project.path().join("main.tex"),
        b"\\documentclass{article}\n",
    )
    .unwrap();
    fs::write(project.path().join("figure.pdf"), b"%PDF-authored-figure").unwrap();
    fs::write(project.path().join("main.pdf"), b"%PDF-build-output").unwrap();
    fs::write(project.path().join("main.bbl"), b"bibliography source\n").unwrap();
    fs::write(project.path().join("main.aux"), b"\\relax\n").unwrap();
    fs::write(project.path().join("main.log"), b"build log\n").unwrap();
    fs::write(project.path().join("main.toc"), b"contents\n").unwrap();
    fs::write(project.path().join("main.out"), b"bookmarks\n").unwrap();
    fs::write(project.path().join("main.fls"), b"input files\n").unwrap();
    fs::write(project.path().join("main.fdb_latexmk"), b"latexmk\n").unwrap();
    fs::write(project.path().join("main.blg"), b"biber log\n").unwrap();
    fs::write(project.path().join("main.bcf"), b"biber control\n").unwrap();
    fs::write(project.path().join("main.run.xml"), b"run xml\n").unwrap();
    fs::write(project.path().join("main.synctex.gz"), b"synctex\n").unwrap();
    fs::write(
        project.path().join("chapters/chapter.aux"),
        b"chapter aux\n",
    )
    .unwrap();
    fs::write(
        project.path().join("assets/logo.png"),
        [0x89_u8, b'P', b'N', b'G'],
    )
    .unwrap();
    fs::write(project.path().join(".env"), b"API-TOKEN-SECRET\n").unwrap();
    fs::write(project.path().join(".env.local"), b"LOCAL-SECRET\n").unwrap();
    fs::write(project.path().join(".env.example"), b"API_TOKEN=example\n").unwrap();
    fs::write(project.path().join(".ssh/id_rsa"), b"OPENSSH-PRIVATE-KEY\n").unwrap();
    fs::write(project.path().join(".aws/credentials"), b"AWS-ACCESS-KEY\n").unwrap();
    fs::write(
        project.path().join(".config/gcloud/credentials.json"),
        b"GCP-ACCESS-TOKEN\n",
    )
    .unwrap();
    fs::write(project.path().join("credentials.json"), b"CI-CREDENTIAL\n").unwrap();
    fs::write(project.path().join("token.json"), b"SESSION-TOKEN\n").unwrap();
    fs::write(project.path().join("id_ed25519"), b"ED25519-PRIVATE-KEY\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let revision = history.capture(&settings(), "Ada", None).unwrap();
    let output = tempdir().unwrap();
    let destination = output.path().join("source.zip");
    let cancel = AtomicBool::new(false);
    history
        .export_source_zip(revision, &destination, &cancel)
        .unwrap();

    let bytes = fs::read(&destination).unwrap();
    let secrets: [&[u8]; 10] = [
        b"API-TOKEN-SECRET".as_slice(),
        b"LOCAL-SECRET",
        b"OPENSSH-PRIVATE-KEY",
        b"AWS-ACCESS-KEY",
        b"GCP-ACCESS-TOKEN",
        b"CI-CREDENTIAL",
        b"SESSION-TOKEN",
        b"ED25519-PRIVATE-KEY",
        b"build log",
        b"\\relax",
    ];
    for secret in secrets {
        assert!(
            !contains(&bytes, secret),
            "{} must not be archived",
            String::from_utf8_lossy(secret)
        );
    }

    let mut archive = read_archive(&destination);
    let entries = names(&mut archive);
    for omitted in [
        "main.aux",
        "main.pdf",
        "main.log",
        "main.toc",
        "main.out",
        "main.fls",
        "main.fdb_latexmk",
        "main.blg",
        "main.bcf",
        "main.run.xml",
        "main.synctex.gz",
        ".env",
        ".env.local",
        ".ssh/",
        ".ssh/id_rsa",
        ".aws/",
        ".aws/credentials",
        ".config/",
        ".config/gcloud/",
        ".config/gcloud/credentials.json",
        "credentials.json",
        "token.json",
        "id_ed25519",
    ] {
        assert!(
            !entries.iter().any(|entry| entry.as_str() == omitted),
            "{omitted} must be omitted"
        );
    }
    for retained in [
        "main.tex",
        "figure.pdf",
        "main.bbl",
        ".env.example",
        "chapters/chapter.aux",
        "assets/logo.png",
    ] {
        assert!(
            entries.iter().any(|entry| entry.as_str() == retained),
            "{retained} must be retained"
        );
    }
    assert_eq!(content(&mut archive, "figure.pdf"), b"%PDF-authored-figure");
    assert_eq!(content(&mut archive, "main.bbl"), b"bibliography source\n");
}

#[test]
fn source_references_to_omitted_build_products_are_refused() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"\\input{main.log}\n").unwrap();
    fs::write(project.path().join("main.log"), b"build log\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let revision = history.capture(&settings(), "Ada", None).unwrap();
    let output = tempdir().unwrap();
    let destination = output.path().join("source.zip");
    let cancel = AtomicBool::new(false);
    let result = history.export_source_zip(revision, &destination, &cancel);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert!(!destination.exists());
    assert!(staging_leftovers(output.path()).is_empty());
}

#[test]
fn a_private_configuration_root_file_is_refused() {
    let project = tempdir().unwrap();
    fs::write(project.path().join(".env"), b"SECRET=1\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let mut root = settings();
    root.root_file = ".env".into();
    let revision = history.capture(&root, "Ada", None).unwrap();
    let output = tempdir().unwrap();
    let destination = output.path().join("source.zip");
    let cancel = AtomicBool::new(false);
    let result = history.export_source_zip(revision, &destination, &cancel);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert!(!destination.exists());
}

#[test]
fn exports_the_selected_revision_rather_than_live_source() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("main.tex"), b"First version\n").unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Introduction\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let first = history.capture(&settings(), "Ada", None).unwrap();
    fs::write(
        project.path().join("main.tex"),
        b"Live edit after capture\n",
    )
    .unwrap();
    fs::write(project.path().join("chapters/later.tex"), b"Later\n").unwrap();
    history.capture(&settings(), "Ada", None).unwrap();

    let output = tempdir().unwrap();
    let destination = output.path().join("source.zip");
    let cancel = AtomicBool::new(false);
    history
        .export_source_zip(first, &destination, &cancel)
        .unwrap();
    assert!(staging_leftovers(output.path()).is_empty());

    let mut archive = read_archive(&destination);
    assert_eq!(
        names(&mut archive),
        vec!["chapters/", "chapters/intro.tex", "main.tex"]
    );
    assert_eq!(content(&mut archive, "main.tex"), b"First version\n");
    assert_eq!(
        content(&mut archive, "chapters/intro.tex"),
        b"Introduction\n"
    );
}

#[test]
fn exports_neither_recovery_metadata_nor_deleted_source() {
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join(".git")).unwrap();
    fs::write(project.path().join("main.tex"), b"Public draft\n").unwrap();
    fs::write(project.path().join("notes.tex"), b"UNPUBLISHED-ARGUMENT\n").unwrap();
    fs::write(project.path().join(".git/config"), b"GIT-PRIVATE-REMOTE\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    history.capture(&settings(), "Ada", None).unwrap();
    fs::remove_file(project.path().join("notes.tex")).unwrap();
    let latest = history.capture(&settings(), "Ada", None).unwrap();

    let output = tempdir().unwrap();
    let destination = output.path().join("source.zip");
    let cancel = AtomicBool::new(false);
    history
        .export_source_zip(latest, &destination, &cancel)
        .unwrap();

    let bytes = fs::read(&destination).unwrap();
    assert!(!contains(&bytes, b"UNPUBLISHED-ARGUMENT"));
    assert!(!contains(&bytes, b"GIT-PRIVATE-REMOTE"));
    let mut archive = read_archive(&destination);
    assert_eq!(names(&mut archive), vec!["main.tex"]);
}

#[cfg(unix)]
#[test]
fn exports_unicode_assets_empty_directories_and_modes() {
    use std::os::unix::fs::PermissionsExt;
    let project = tempdir().unwrap();
    fs::create_dir_all(project.path().join("图/空")).unwrap();
    fs::create_dir(project.path().join("assets")).unwrap();
    fs::write(project.path().join("图/章节.tex"), "章节\n").unwrap();
    fs::write(
        project.path().join("assets/logo.bin"),
        [0_u8, 0x89, b'P', b'N', b'G', 0xff],
    )
    .unwrap();
    fs::write(project.path().join("build.sh"), b"#!/bin/sh\n").unwrap();
    fs::write(project.path().join("private.tex"), b"Secret\n").unwrap();
    fs::set_permissions(project.path().join("图"), fs::Permissions::from_mode(0o750)).unwrap();
    fs::set_permissions(
        project.path().join("图/空"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::set_permissions(
        project.path().join("build.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::set_permissions(
        project.path().join("private.tex"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let mut history = History::create(project.path()).unwrap();
    let revision = history.capture(&settings(), "Ada", None).unwrap();

    let output = tempdir().unwrap();
    let destination = output.path().join("source.zip");
    let cancel = AtomicBool::new(false);
    history
        .export_source_zip(revision, &destination, &cancel)
        .unwrap();

    let mut archive = read_archive(&destination);
    let mut modes = BTreeMap::new();
    let mut unicode_raw = Vec::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index).unwrap();
        let name = entry.name().unwrap().into_owned();
        let mode = entry.unix_mode().unwrap() & 0o777;
        modes.insert(name.clone(), (mode, entry.is_dir()));
        if name == "图/章节.tex" {
            unicode_raw = entry.name_raw().to_vec();
        }
    }
    assert_eq!(modes.get("图/"), Some(&(0o750, true)));
    assert_eq!(modes.get("图/空/"), Some(&(0o700, true)));
    assert_eq!(modes.get("build.sh"), Some(&(0o755, false)));
    assert_eq!(modes.get("private.tex"), Some(&(0o600, false)));
    assert_eq!(unicode_raw, "图/章节.tex".as_bytes());
    assert_eq!(
        content(&mut archive, "assets/logo.bin"),
        vec![0_u8, 0x89, b'P', b'N', b'G', 0xff]
    );
}

#[test]
fn reexporting_one_revision_is_byte_identical() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Document\n").unwrap();
    fs::write(project.path().join("figure.pdf"), b"%PDF-source-asset").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let revision = history.capture(&settings(), "Ada", None).unwrap();

    let output = tempdir().unwrap();
    let first = output.path().join("first.zip");
    let second = output.path().join("second.zip");
    let cancel = AtomicBool::new(false);
    history
        .export_source_zip(revision, &first, &cancel)
        .unwrap();
    history
        .export_source_zip(revision, &second, &cancel)
        .unwrap();

    assert_eq!(fs::read(&first).unwrap(), fs::read(&second).unwrap());
    let mut archive = read_archive(&first);
    for index in 0..archive.len() {
        assert_eq!(
            archive.by_index(index).unwrap().last_modified(),
            Some(DateTime::default())
        );
    }
    assert_eq!(content(&mut archive, "figure.pdf"), b"%PDF-source-asset");
}

#[test]
fn cancellation_preserves_an_existing_destination_and_cleans_staging() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Document\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let revision = history.capture(&settings(), "Ada", None).unwrap();

    let output = tempdir().unwrap();
    let existing = output.path().join("source.zip");
    fs::write(&existing, b"Existing export\n").unwrap();
    let cancel = AtomicBool::new(true);
    let result = history.export_source_zip(revision, &existing, &cancel);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert_eq!(fs::read(&existing).unwrap(), b"Existing export\n");
    assert!(staging_leftovers(output.path()).is_empty());

    let fresh = output.path().join("fresh.zip");
    let result = history.export_source_zip(revision, &fresh, &cancel);
    assert!(result.is_err());
    assert!(!fresh.exists());
    assert!(staging_leftovers(output.path()).is_empty());
}

#[test]
fn an_existing_destination_is_never_replaced() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Document\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let revision = history.capture(&settings(), "Ada", None).unwrap();

    let output = tempdir().unwrap();
    let destination = output.path().join("source.zip");
    fs::write(&destination, b"Earlier export\n").unwrap();
    let cancel = AtomicBool::new(false);
    let result = history.export_source_zip(revision, &destination, &cancel);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&destination).unwrap(), b"Earlier export\n");
    assert!(staging_leftovers(output.path()).is_empty());
}

#[test]
fn a_corrupt_history_object_is_not_exported() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Document\n").unwrap();
    fs::write(project.path().join("asset.bin"), b"Asset\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let revision = history.capture(&settings(), "Ada", None).unwrap();
    let object = history.revision(revision).unwrap().files[1].object.clone();
    fs::write(
        project.path().join(".openlatex/objects").join(&object),
        b"corrupt",
    )
    .unwrap();

    let output = tempdir().unwrap();
    let destination = output.path().join("source.zip");
    let cancel = AtomicBool::new(false);
    let result = history.export_source_zip(revision, &destination, &cancel);
    assert!(result.is_err());
    assert!(!destination.exists());
    assert!(staging_leftovers(output.path()).is_empty());
}

#[test]
fn malformed_object_references_are_rejected() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Document\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let revision = history.capture(&settings(), "Ada", None).unwrap();
    drop(history);

    let output = tempdir().unwrap();
    let destination = output.path().join("source.zip");
    let cancel = AtomicBool::new(false);
    for object in ["0".repeat(64), "not-a-history-object".to_owned()] {
        replace_object(project.path(), revision, "main.tex", &object);
        {
            let history = History::open(project.path()).unwrap();
            let result = history.export_source_zip(revision, &destination, &cancel);
            assert!(result.is_err(), "{object} must be rejected");
            assert!(!destination.exists());
        }
        assert!(staging_leftovers(output.path()).is_empty());
    }
}

#[test]
fn malformed_history_paths_are_rejected_without_writing_anything() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Document\n").unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Introduction\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let revision = history.capture(&settings(), "Ada", None).unwrap();
    drop(history);

    let output = tempdir().unwrap();
    let cancel = AtomicBool::new(false);
    for malformed in [
        "../escape.tex",
        "/absolute.tex",
        "dir\\file.tex",
        "double//separator.tex",
        "trailing-slash.tex/",
        ".openlatex/private.tex",
        "chapters/../intro.tex",
        "chapters/./intro.tex",
    ] {
        replace_file_path(project.path(), revision, "main.tex", malformed);
        {
            let history = History::open(project.path()).unwrap();
            let destination = output.path().join("source.zip");
            let result = history.export_source_zip(revision, &destination, &cancel);
            assert!(result.is_err(), "{malformed} must be rejected");
            assert!(!destination.exists());
        }
        assert!(staging_leftovers(output.path()).is_empty());
        replace_file_path(project.path(), revision, malformed, "main.tex");
    }
}

#[test]
fn colliding_paths_in_damaged_history_are_rejected() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Document\n").unwrap();
    fs::create_dir(project.path().join("chapters")).unwrap();
    fs::write(project.path().join("chapters/intro.tex"), b"Introduction\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let revision = history.capture(&settings(), "Ada", None).unwrap();
    drop(history);

    let output = tempdir().unwrap();
    let cancel = AtomicBool::new(false);
    for colliding in ["MAIN.TEX", "main.tex/inner.tex", "chapters"] {
        replace_file_path(project.path(), revision, "chapters/intro.tex", colliding);
        {
            let history = History::open(project.path()).unwrap();
            let destination = output.path().join("source.zip");
            let result = history.export_source_zip(revision, &destination, &cancel);
            assert!(result.is_err(), "{colliding} must be rejected");
            assert!(!destination.exists());
        }
        replace_file_path(project.path(), revision, colliding, "chapters/intro.tex");
    }
}

#[test]
fn destinations_inside_the_project_or_missing_are_refused() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Document\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    let revision = history.capture(&settings(), "Ada", None).unwrap();
    let output = tempdir().unwrap();
    let cancel = AtomicBool::new(false);

    let inside = project.path().join("source.zip");
    let result = history.export_source_zip(revision, &inside, &cancel);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert!(!inside.exists());

    let metadata = project.path().join(".openlatex/source.zip");
    let result = history.export_source_zip(revision, &metadata, &cancel);
    assert!(result.is_err());
    assert!(!metadata.exists());

    let folder = output.path().join("folder");
    fs::create_dir(&folder).unwrap();
    let result = history.export_source_zip(revision, &folder, &cancel);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);

    let missing = output.path().join("missing/source.zip");
    let result = history.export_source_zip(revision, &missing, &cancel);
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
    assert!(!missing.exists());
}

#[test]
fn a_missing_revision_produces_no_archive() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.tex"), b"Document\n").unwrap();
    let mut history = History::create(project.path()).unwrap();
    history.capture(&settings(), "Ada", None).unwrap();
    let output = tempdir().unwrap();
    let destination = output.path().join("source.zip");
    let cancel = AtomicBool::new(false);
    let result = history.export_source_zip(42, &destination, &cancel);
    assert!(result.is_err());
    assert!(!destination.exists());
    assert!(staging_leftovers(output.path()).is_empty());
}

#[cfg(unix)]
#[test]
fn an_extracted_export_is_an_independent_source_tree() {
    use std::os::unix::fs::PermissionsExt;
    let project = tempdir().unwrap();
    fs::create_dir_all(project.path().join("assets/empty")).unwrap();
    fs::create_dir(project.path().join("图")).unwrap();
    fs::write(project.path().join("main.tex"), b"Document\n").unwrap();
    fs::write(project.path().join("图/章节.tex"), "章节\n").unwrap();
    fs::write(project.path().join("build.sh"), b"#!/bin/sh\n").unwrap();
    fs::set_permissions(
        project.path().join("build.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let mut history = History::create(project.path()).unwrap();
    let revision = history.capture(&settings(), "Ada", None).unwrap();
    let output = tempdir().unwrap();
    let destination = output.path().join("source.zip");
    let cancel = AtomicBool::new(false);
    history
        .export_source_zip(revision, &destination, &cancel)
        .unwrap();

    let extracted = tempdir().unwrap();
    let mut archive = read_archive(&destination);
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).unwrap();
        let target = extracted.path().join(entry.enclosed_name().unwrap());
        if entry.is_dir() {
            fs::create_dir_all(&target).unwrap();
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            let mut file = File::create(&target).unwrap();
            io::copy(&mut entry, &mut file).unwrap();
        }
        let mode = entry.unix_mode().unwrap() & 0o777;
        fs::set_permissions(&target, fs::Permissions::from_mode(mode)).unwrap();
    }

    assert_eq!(
        fs::read(extracted.path().join("main.tex")).unwrap(),
        b"Document\n"
    );
    assert_eq!(
        fs::read(extracted.path().join("图/章节.tex")).unwrap(),
        "章节\n".as_bytes()
    );
    assert!(extracted.path().join("assets/empty").is_dir());
    let build = fs::metadata(extracted.path().join("build.sh")).unwrap();
    assert_eq!(build.permissions().mode() & 0o777, 0o755);
}
