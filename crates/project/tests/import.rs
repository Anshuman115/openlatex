#![cfg(any(target_os = "macos", target_os = "linux"))]

use openlatex_project::import::{
    ImportLimits, import_source_folder, import_source_folder_with_limits, import_source_zip,
    import_source_zip_with_limits,
};
use std::{
    ffi::CString,
    fs,
    io::{self, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{PermissionsExt, symlink},
    },
    path::Path,
    sync::atomic::AtomicBool,
};
use tempfile::tempdir;
use zip::{
    CompressionMethod,
    write::{SimpleFileOptions, ZipWriter},
};

const MAIN_TEX: &str = "\\documentclass{article}\n\\begin{document}\nHello\n\\end{document}\n";

fn write_archive(path: &Path, build: impl FnOnce(&mut ZipWriter<fs::File>)) {
    let file = fs::File::create(path).unwrap();
    let mut writer = ZipWriter::new(file);
    build(&mut writer);
    writer.finish().unwrap();
}

fn add_file(writer: &mut ZipWriter<fs::File>, name: &str, content: &[u8], mode: u32) {
    writer
        .start_file(
            name,
            SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(mode),
        )
        .unwrap();
    writer.write_all(content).unwrap();
}

fn add_directory(writer: &mut ZipWriter<fs::File>, name: &str) {
    writer
        .add_directory(name, SimpleFileOptions::default().unix_permissions(0o755))
        .unwrap();
}

fn staged_leftovers(parent: &Path) -> Vec<String> {
    let mut leftovers = Vec::new();
    for entry in fs::read_dir(parent).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        if name.starts_with(".openlatex-import-") {
            leftovers.push(name);
        }
    }
    leftovers
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

struct RawEntry<'a> {
    name: &'a [u8],
    data: &'a [u8],
    mode: u32,
    flags: u16,
    corrupt: bool,
}

fn raw_file<'a>(name: &'a [u8], data: &'a [u8]) -> RawEntry<'a> {
    RawEntry {
        name,
        data,
        mode: 0o100644,
        flags: 0,
        corrupt: false,
    }
}

fn raw_archive(entries: &[RawEntry<'_>]) -> Vec<u8> {
    let mut body = Vec::new();
    let mut central = Vec::new();
    for entry in entries {
        let offset = body.len() as u32;
        let checksum = if entry.corrupt {
            crc32(entry.data) ^ 0xFFFF_FFFF
        } else {
            crc32(entry.data)
        };
        let size = entry.data.len() as u32;
        body.extend_from_slice(b"PK\x03\x04");
        body.extend_from_slice(&20u16.to_le_bytes());
        body.extend_from_slice(&entry.flags.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&checksum.to_le_bytes());
        body.extend_from_slice(&size.to_le_bytes());
        body.extend_from_slice(&size.to_le_bytes());
        body.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(entry.name);
        body.extend_from_slice(entry.data);

        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&0x031Eu16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&entry.flags.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&checksum.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&(entry.mode << 16).to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(entry.name);
    }
    let central_offset = body.len() as u32;
    body.extend_from_slice(&central);
    let count = entries.len() as u16;
    body.extend_from_slice(b"PK\x05\x06");
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&count.to_le_bytes());
    body.extend_from_slice(&count.to_le_bytes());
    body.extend_from_slice(&(central.len() as u32).to_le_bytes());
    body.extend_from_slice(&central_offset.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 0 {
                crc >> 1
            } else {
                (crc >> 1) ^ 0xEDB8_8320
            };
        }
    }
    !crc
}

fn write_raw_archive(path: &Path, entries: &[RawEntry<'_>]) {
    fs::write(path, raw_archive(entries)).unwrap();
}

#[test]
fn imports_a_multifile_source_zip_with_assets_and_empty_folders() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("paper.zip");
    let chapter = "A chapter without a document class.\n";
    let bibliography = "@article{key, title={T}}\n";
    let class = "\\ProvidesClass{custom}\n";
    let style = "\\ProvidesPackage{custom}\n";
    let asset: &[u8] = b"\x89PNG\r\n\x1a\n\x00\xff\xfe binary payload";

    write_archive(&archive, |writer| {
        add_directory(writer, "chapters");
        add_directory(writer, "figures");
        add_directory(writer, "empty");
        add_file(writer, "main.tex", MAIN_TEX.as_bytes(), 0o644);
        add_file(writer, "chapters/intro.tex", chapter.as_bytes(), 0o644);
        add_file(writer, "refs.bib", bibliography.as_bytes(), 0o600);
        add_file(writer, "custom.cls", class.as_bytes(), 0o644);
        add_file(writer, "custom.sty", style.as_bytes(), 0o644);
        add_file(writer, "figures/plot.png", asset, 0o644);
    });

    let destination = workspace.path().join("paper");
    let report = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap();

    assert_eq!(report.files, 6);
    assert_eq!(
        report.bytes,
        (MAIN_TEX.len()
            + chapter.len()
            + bibliography.len()
            + class.len()
            + style.len()
            + asset.len()) as u64
    );
    assert_eq!(
        fs::read(destination.join("main.tex")).unwrap(),
        MAIN_TEX.as_bytes()
    );
    assert_eq!(
        fs::read(destination.join("figures/plot.png")).unwrap(),
        asset
    );
    assert_eq!(
        fs::read(destination.join("custom.cls")).unwrap(),
        class.as_bytes()
    );
    assert!(destination.join("empty").is_dir());
    assert!(destination.join("chapters").is_dir());
    assert_eq!(mode_of(&destination.join("main.tex")), 0o644);
    assert_eq!(mode_of(&destination.join("refs.bib")), 0o600);
    assert_eq!(report.root_candidates, vec!["main.tex".to_owned()]);
    assert_eq!(report.excluded_metadata, Vec::<String>::new());
    assert!(staged_leftovers(workspace.path()).is_empty());
}

#[test]
fn keeps_posix_file_modes_and_strips_privileged_bits() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("scripts.zip");
    write_archive(&archive, |writer| {
        add_directory(writer, "docs");
        writer
            .start_file(
                "tool.sh",
                SimpleFileOptions::default().external_attributes(0o4755u32 << 16),
            )
            .unwrap();
        writer.write_all(b"#!/bin/sh\necho hi\n").unwrap();
        add_file(writer, "notes.txt", b"text\n", 0o640);
        add_file(writer, "docs/readme.tex", b"Plain text\n", 0o644);
    });

    let destination = workspace.path().join("scripts");
    let report = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap();

    assert_eq!(report.files, 3);
    assert_eq!(mode_of(&destination.join("tool.sh")), 0o755);
    assert_eq!(mode_of(&destination.join("notes.txt")), 0o640);
    assert_eq!(mode_of(&destination.join("docs")), 0o755);
    assert!((mode_of(&destination.join("docs")) & 0o7000) == 0);
}

#[test]
fn imports_a_source_folder_and_reports_excluded_metadata() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("existing");
    fs::create_dir_all(source.join("chapters")).unwrap();
    fs::create_dir_all(source.join(".git/objects")).unwrap();
    fs::create_dir_all(source.join(".openlatex")).unwrap();
    fs::create_dir_all(source.join("empty")).unwrap();
    fs::write(source.join("main.tex"), MAIN_TEX).unwrap();
    fs::write(source.join("chapters/章.tex"), "Unicode chapter\n").unwrap();
    fs::write(source.join(".git/config"), "private repository metadata").unwrap();
    fs::write(source.join(".openlatex/history.sqlite"), "private history").unwrap();

    let destination = workspace.path().join("imported");
    let report = import_source_folder(&source, &destination, &AtomicBool::new(false)).unwrap();

    assert_eq!(report.files, 2);
    assert_eq!(
        report.bytes,
        (MAIN_TEX.len() + "Unicode chapter\n".len()) as u64
    );
    assert_eq!(
        report.excluded_metadata,
        vec![".git".to_owned(), ".openlatex".to_owned()]
    );
    assert_eq!(
        fs::read(destination.join("chapters/章.tex")).unwrap(),
        "Unicode chapter\n".as_bytes()
    );
    assert!(destination.join("empty").is_dir());
    assert!(!destination.join(".git").exists());
    assert!(!destination.join(".openlatex").exists());
    assert!(source.join(".git/config").exists());
    assert_eq!(report.root_candidates, vec!["main.tex".to_owned()]);
    assert!(staged_leftovers(workspace.path()).is_empty());
}

#[test]
fn rejects_parent_traversal_without_touching_outside_files() {
    let workspace = tempdir().unwrap();
    let outside = workspace.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep.txt"), "keep me").unwrap();
    let archive = workspace.path().join("escape.zip");
    write_archive(&archive, |writer| {
        add_file(writer, "ok.tex", b"fine\n", 0o644);
        add_file(writer, "../outside/keep.txt", b"overwritten", 0o644);
    });

    let destination = workspace.path().join("escaped");
    let error = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("../outside/keep.txt"), "{error}");
    assert!(!destination.exists());
    assert_eq!(
        fs::read_to_string(outside.join("keep.txt")).unwrap(),
        "keep me"
    );
    assert!(staged_leftovers(workspace.path()).is_empty());
}

#[test]
fn rejects_absolute_windows_and_unclean_entry_names() {
    let workspace = tempdir().unwrap();
    let hostile = [
        "/absolute.tex",
        "C:/drive.tex",
        "a\\windows.tex",
        "a//empty.tex",
        "./current.tex",
        "a/./current.tex",
        "a/../parent.tex",
        "nul\u{0}.tex",
        "control\u{7}.tex",
        "drive:name.tex",
    ];
    for (index, name) in hostile.into_iter().enumerate() {
        let archive = workspace.path().join(format!("hostile-{index}.zip"));
        write_raw_archive(&archive, &[raw_file(name.as_bytes(), b"content\n")]);
        let destination = workspace.path().join(format!("hostile-{index}"));
        let error = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{name}");
        assert!(error.to_string().contains("ZIP archive"), "{error}");
        assert!(!destination.exists(), "{name}");
    }
    assert!(staged_leftovers(workspace.path()).is_empty());
}

#[test]
fn rejects_symbolic_link_entries() {
    let workspace = tempdir().unwrap();
    let target = workspace.path().join("secret.tex");
    fs::write(&target, "outside the archive").unwrap();
    let archive = workspace.path().join("links.zip");
    write_archive(&archive, |writer| {
        writer
            .add_symlink(
                "escape.tex",
                target.to_str().unwrap(),
                SimpleFileOptions::default(),
            )
            .unwrap();
    });

    let destination = workspace.path().join("links");
    let error = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert!(error.to_string().contains("symbolic link"), "{error}");
    assert!(!destination.exists());
    assert_eq!(fs::read_to_string(&target).unwrap(), "outside the archive");
}

#[test]
fn rejects_reserved_project_metadata_entries() {
    let workspace = tempdir().unwrap();
    for name in [
        ".git/config",
        ".openlatex/history.sqlite",
        "chapters/.git/config",
    ] {
        let archive = workspace.path().join("metadata.zip");
        write_archive(&archive, |writer| {
            add_file(writer, name, b"metadata\n", 0o644);
        });
        let destination = workspace.path().join("metadata");
        let error = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{name}");
        assert!(error.to_string().contains("metadata"), "{error}");
        assert!(!destination.exists(), "{name}");
    }

    let archive = workspace.path().join("metadata-directory.zip");
    write_archive(&archive, |writer| {
        add_directory(writer, ".git");
    });
    let destination = workspace.path().join("metadata-directory");
    let error = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(!destination.exists());
}

#[test]
fn rejects_names_that_collide_on_a_case_insensitive_filesystem() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("case.zip");
    write_archive(&archive, |writer| {
        add_file(writer, "Main.tex", b"one\n", 0o644);
        add_file(writer, "main.tex", b"two\n", 0o644);
    });

    let destination = workspace.path().join("case");
    let error = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    let message = error.to_string();
    assert!(message.contains("Main.tex"), "{message}");
    assert!(message.contains("main.tex"), "{message}");
    assert!(!destination.exists());
}

#[test]
fn rejects_duplicate_entry_names() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("duplicate.zip");
    write_raw_archive(
        &archive,
        &[
            raw_file(b"main.tex", b"first\n"),
            raw_file(b"main.tex", b"second\n"),
        ],
    );

    let destination = workspace.path().join("duplicate");
    let error = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("duplicate"), "{error}");
    assert!(!destination.exists());
}

#[test]
fn rejects_entry_names_that_are_not_utf8() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("encoding.zip");
    write_raw_archive(&archive, &[raw_file(b"\xff\xfe\xfd.tex", b"content\n")]);

    let destination = workspace.path().join("encoding");
    let error = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("valid UTF-8"), "{error}");
    assert!(!destination.exists());
}

#[test]
fn rejects_text_that_is_not_utf8_in_an_archive() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("latin1.zip");
    write_archive(&archive, |writer| {
        add_file(writer, "main.tex", b"caf\xe9 au lait\n", 0o644);
    });

    let destination = workspace.path().join("latin1");
    let error = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert!(error.to_string().contains("UTF-8"), "{error}");
    assert!(!destination.exists());
    assert!(staged_leftovers(workspace.path()).is_empty());
}

#[test]
fn rejects_text_that_is_not_utf8_in_a_folder() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("legacy");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("refs.bib"), b"author = {M\xfcller}\n").unwrap();

    let destination = workspace.path().join("legacy-import");
    let error = import_source_folder(&source, &destination, &AtomicBool::new(false)).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert!(error.to_string().contains("refs.bib"), "{error}");
    assert!(!destination.exists());
    assert!(staged_leftovers(workspace.path()).is_empty());
}

#[test]
fn accepts_multibyte_text_split_across_read_boundaries() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("boundary.zip");
    let mut content = vec![b'a'; 64 * 1024 - 1];
    content.extend_from_slice("é".as_bytes());
    content.extend_from_slice(b"\n");
    write_archive(&archive, |writer| {
        add_file(writer, "main.tex", &content, 0o644);
    });

    let destination = workspace.path().join("boundary");
    let report = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap();
    assert_eq!(report.bytes, content.len() as u64);
    assert_eq!(fs::read(destination.join("main.tex")).unwrap(), content);
}

#[test]
fn enforces_entry_file_and_total_limits() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("limits.zip");
    write_archive(&archive, |writer| {
        add_file(writer, "main.tex", b"123456789", 0o644);
        add_file(writer, "extra.tex", b"12345678", 0o644);
        add_file(writer, "more.tex", b"12345678", 0o644);
    });

    let per_file = ImportLimits {
        max_file_bytes: 8,
        ..ImportLimits::default()
    };
    let destination = workspace.path().join("per-file");
    let error =
        import_source_zip_with_limits(&archive, &destination, &AtomicBool::new(false), &per_file)
            .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("per-file"), "{error}");
    assert!(!destination.exists());

    let total = ImportLimits {
        max_total_bytes: 10,
        ..ImportLimits::default()
    };
    let destination = workspace.path().join("total");
    let error =
        import_source_zip_with_limits(&archive, &destination, &AtomicBool::new(false), &total)
            .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(!destination.exists());

    let entries = ImportLimits {
        max_entries: 2,
        ..ImportLimits::default()
    };
    let destination = workspace.path().join("entries");
    let error =
        import_source_zip_with_limits(&archive, &destination, &AtomicBool::new(false), &entries)
            .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("entry import limit"), "{error}");
    assert!(!destination.exists());
    assert!(staged_leftovers(workspace.path()).is_empty());
}

#[test]
fn enforces_folder_import_limits() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("source");
    fs::create_dir_all(source.join("a/b")).unwrap();
    fs::write(source.join("main.tex"), b"123456789").unwrap();
    fs::write(source.join("a/b/deep.tex"), b"x").unwrap();

    let per_file = ImportLimits {
        max_file_bytes: 8,
        ..ImportLimits::default()
    };
    let destination = workspace.path().join("limited");
    let error =
        import_source_folder_with_limits(&source, &destination, &AtomicBool::new(false), &per_file)
            .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("per-file"), "{error}");
    assert!(!destination.exists());

    let depth = ImportLimits {
        max_path_depth: 2,
        ..ImportLimits::default()
    };
    let destination = workspace.path().join("deep");
    let error =
        import_source_folder_with_limits(&source, &destination, &AtomicBool::new(false), &depth)
            .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("nested"), "{error}");
    assert!(!destination.exists());
    assert!(staged_leftovers(workspace.path()).is_empty());
}

#[test]
fn rejects_excessive_compression_ratio() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("bomb.zip");
    let payload = vec![0u8; 64 * 1024];
    write_archive(&archive, |writer| {
        writer
            .start_file(
                "bomb.tex",
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
            )
            .unwrap();
        writer.write_all(&payload).unwrap();
    });

    let limits = ImportLimits {
        max_compression_ratio: 2,
        ..ImportLimits::default()
    };
    let destination = workspace.path().join("bomb");
    let error =
        import_source_zip_with_limits(&archive, &destination, &AtomicBool::new(false), &limits)
            .unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("compression"), "{error}");
    assert!(!destination.exists());
}

#[test]
fn cancellation_leaves_no_project_and_no_staging() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("paper.zip");
    write_archive(&archive, |writer| {
        add_file(writer, "main.tex", MAIN_TEX.as_bytes(), 0o644);
    });
    let destination = workspace.path().join("cancelled");
    let error = import_source_zip(&archive, &destination, &AtomicBool::new(true)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert!(!destination.exists());

    let source = workspace.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("main.tex"), MAIN_TEX).unwrap();
    let folder_destination = workspace.path().join("folder-cancelled");
    let error =
        import_source_folder(&source, &folder_destination, &AtomicBool::new(true)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert!(!folder_destination.exists());
    assert!(staged_leftovers(workspace.path()).is_empty());
}

#[test]
fn refuses_to_replace_an_existing_project() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("paper.zip");
    write_archive(&archive, |writer| {
        add_file(writer, "main.tex", MAIN_TEX.as_bytes(), 0o644);
    });
    let destination = workspace.path().join("existing");
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("sentinel.txt"), "keep me").unwrap();

    let error = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        fs::read_to_string(destination.join("sentinel.txt")).unwrap(),
        "keep me"
    );
    assert!(!destination.join("main.tex").exists());

    let source = workspace.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("main.tex"), MAIN_TEX).unwrap();
    let folder_destination = workspace.path().join("existing-folder");
    fs::create_dir(&folder_destination).unwrap();
    fs::write(folder_destination.join("sentinel.txt"), "keep me").unwrap();
    let error =
        import_source_folder(&source, &folder_destination, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        fs::read_to_string(folder_destination.join("sentinel.txt")).unwrap(),
        "keep me"
    );
    assert!(!folder_destination.join("main.tex").exists());
    assert!(staged_leftovers(workspace.path()).is_empty());
}

#[test]
fn rejects_a_symlinked_source_folder() {
    let workspace = tempdir().unwrap();
    let real = workspace.path().join("real");
    fs::create_dir(&real).unwrap();
    fs::write(real.join("main.tex"), MAIN_TEX).unwrap();
    let linked = workspace.path().join("linked");
    symlink(&real, &linked).unwrap();

    let destination = workspace.path().join("imported");
    let error = import_source_folder(&linked, &destination, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("symbolic link"), "{error}");
    assert!(!destination.exists());
}

#[test]
fn rejects_symbolic_links_inside_a_source_folder() {
    let workspace = tempdir().unwrap();
    let outside = workspace.path().join("outside.tex");
    fs::write(&outside, "outside the project").unwrap();
    let source = workspace.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("main.tex"), MAIN_TEX).unwrap();
    symlink(&outside, source.join("escape.tex")).unwrap();

    let destination = workspace.path().join("imported");
    let error = import_source_folder(&source, &destination, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert!(error.to_string().contains("escape.tex"), "{error}");
    assert!(!destination.exists());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "outside the project");
}

#[test]
fn rejects_hard_linked_source_files() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("main.tex"), MAIN_TEX).unwrap();
    fs::hard_link(source.join("main.tex"), source.join("copy.tex")).unwrap();

    let destination = workspace.path().join("imported");
    let error = import_source_folder(&source, &destination, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert!(error.to_string().contains("hard link"), "{error}");
    assert!(!destination.exists());
}

#[test]
fn rejects_special_files_in_a_source_folder() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("main.tex"), MAIN_TEX).unwrap();
    let pipe = source.join("pipe");
    let name = CString::new(pipe.as_os_str().as_bytes()).unwrap();
    let created = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
    assert_eq!(created, 0, "the test could not create a FIFO");

    let destination = workspace.path().join("imported");
    let error = import_source_folder(&source, &destination, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert!(error.to_string().contains("pipe"), "{error}");
    assert!(!destination.exists());
}

#[test]
fn reports_root_candidates_found_outside_comments() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("roots.zip");
    write_archive(&archive, |writer| {
        add_file(
            writer,
            "main.tex",
            b"% \\documentclass{article}\nPlain text without a document class.\n",
            0o644,
        );
        add_file(
            writer,
            "appendix.tex",
            b"\\begin{document}\nAppendix\n\\end{document}\n",
            0o644,
        );
        add_file(
            writer,
            "escaped.tex",
            b"100\\% \\documentclass{article}\n",
            0o644,
        );
        add_file(writer, "chapter.tex", b"Included chapter.\n", 0o644);
    });

    let destination = workspace.path().join("roots");
    let report = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap();
    assert_eq!(
        report.root_candidates,
        vec!["appendix.tex".to_owned(), "escaped.tex".to_owned()]
    );
}

#[test]
fn falls_back_to_every_tex_file_when_no_root_is_marked() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("plain.zip");
    write_archive(&archive, |writer| {
        add_file(writer, "one.tex", b"First\n", 0o644);
        add_file(writer, "chapters/two.tex", b"Second\n", 0o644);
        add_file(writer, "notes.txt", b"Not TeX\n", 0o644);
    });

    let destination = workspace.path().join("plain");
    let report = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap();
    assert_eq!(
        report.root_candidates,
        vec!["chapters/two.tex".to_owned(), "one.tex".to_owned()]
    );
}

#[test]
fn preserves_unicode_entry_names() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("unicode.zip");
    write_archive(&archive, |writer| {
        add_file(writer, "章/節.tex", "Unicode content\n".as_bytes(), 0o644);
        add_file(writer, "café.tex", b"Cafe\n", 0o644);
    });

    let destination = workspace.path().join("unicode");
    let report = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap();
    assert_eq!(report.files, 2);
    assert_eq!(
        fs::read(destination.join("章/節.tex")).unwrap(),
        "Unicode content\n".as_bytes()
    );
    assert_eq!(fs::read(destination.join("café.tex")).unwrap(), b"Cafe\n");
}

#[cfg(target_os = "macos")]
#[test]
fn rejects_names_that_the_filesystem_treats_as_equivalent() {
    let workspace = tempdir().unwrap();
    let probe = workspace.path().join("café.probe");
    fs::write(&probe, "probe").unwrap();
    if !workspace.path().join("cafe\u{301}.probe").exists() {
        return;
    }
    let archive = workspace.path().join("equivalent.zip");
    write_raw_archive(
        &archive,
        &[
            raw_file("café.tex".as_bytes(), b"one\n"),
            raw_file("cafe\u{301}.tex".as_bytes(), b"two\n"),
        ],
    );

    let destination = workspace.path().join("equivalent");
    let error = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(!destination.exists());
}

#[test]
fn rejects_paths_deeper_than_the_limit() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("deep.zip");
    write_archive(&archive, |writer| {
        add_file(writer, "a/b/c.tex", b"Deep\n", 0o644);
    });

    let limits = ImportLimits {
        max_path_depth: 2,
        ..ImportLimits::default()
    };
    let destination = workspace.path().join("deep");
    let error =
        import_source_zip_with_limits(&archive, &destination, &AtomicBool::new(false), &limits)
            .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("nested"), "{error}");
    assert!(!destination.exists());
}

#[test]
fn rejects_corrupt_archive_data() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("corrupt.zip");
    write_raw_archive(
        &archive,
        &[RawEntry {
            corrupt: true,
            ..raw_file(b"main.tex", b"Unverified content\n")
        }],
    );

    let destination = workspace.path().join("corrupt");
    let error = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(!destination.exists());
    assert!(staged_leftovers(workspace.path()).is_empty());
}

#[test]
fn rejects_encrypted_archives() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("encrypted.zip");
    write_raw_archive(
        &archive,
        &[RawEntry {
            flags: 1,
            ..raw_file(b"main.tex", b"Secret\n")
        }],
    );

    let destination = workspace.path().join("encrypted");
    let error = import_source_zip(&archive, &destination, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert!(!destination.exists());
}

#[test]
fn refuses_a_destination_inside_the_imported_folder() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("main.tex"), MAIN_TEX).unwrap();
    let destination = source.join("nested");

    let error = import_source_folder(&source, &destination, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("inside the folder"), "{error}");
    assert!(!destination.exists());
}

#[test]
fn refuses_unclean_destination_paths_and_missing_parents() {
    let workspace = tempdir().unwrap();
    let archive = workspace.path().join("paper.zip");
    write_archive(&archive, |writer| {
        add_file(writer, "main.tex", MAIN_TEX.as_bytes(), 0o644);
    });

    let unclean = workspace.path().join("folder").join("..").join("elsewhere");
    let error = import_source_zip(&archive, &unclean, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

    let missing_parent = workspace.path().join("missing").join("paper");
    let error = import_source_zip(&archive, &missing_parent, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert!(!missing_parent.exists());
    assert!(staged_leftovers(workspace.path()).is_empty());
}

#[test]
fn imports_an_empty_folder_as_an_empty_project() {
    let workspace = tempdir().unwrap();
    let source = workspace.path().join("empty-source");
    fs::create_dir(&source).unwrap();
    let destination = workspace.path().join("empty-project");

    let report = import_source_folder(&source, &destination, &AtomicBool::new(false)).unwrap();
    assert_eq!(report.files, 0);
    assert_eq!(report.bytes, 0);
    assert!(report.root_candidates.is_empty());
    assert!(destination.is_dir());
}
