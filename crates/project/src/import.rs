//! Staged, containment-checked import of existing LaTeX projects.
//!
//! Folder and source-ZIP imports are validated and written into a private staging folder that
//! lives next to the destination. The staged tree is published with a single exclusive rename,
//! so an existing project is never replaced, a failed import leaves no partial project behind,
//! and entries can never be written outside the new project folder.

use serde::Serialize;
use std::{io, path::Path, sync::atomic::AtomicBool};

/// Ceilings that bound what a single import may create.
///
/// The defaults fit a large thesis with fonts and figures (including PDF assets of a few
/// hundred pages) while keeping decompression bombs and runaway archives out.
#[derive(Clone, Copy, Debug)]
pub struct ImportLimits {
    /// Maximum number of files and folders, including empty folders.
    pub max_entries: u64,
    /// Maximum total bytes of file content after expansion.
    pub max_total_bytes: u64,
    /// Maximum bytes for one file after expansion.
    pub max_file_bytes: u64,
    /// Maximum number of path components in one entry.
    pub max_path_depth: usize,
    /// Maximum expansion ratio between stored and expanded size.
    pub max_compression_ratio: u64,
}

impl Default for ImportLimits {
    fn default() -> Self {
        Self {
            max_entries: 20_000,
            max_total_bytes: 2 * 1024 * 1024 * 1024,
            max_file_bytes: 128 * 1024 * 1024,
            max_path_depth: 64,
            max_compression_ratio: 1_000,
        }
    }
}

/// Result of a completed import.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    /// Number of regular files written.
    pub files: u64,
    /// Number of file content bytes written.
    pub bytes: u64,
    /// Relative paths of root-document candidates, ordered for display.
    pub root_candidates: Vec<String>,
    /// Project metadata excluded from a folder import, relative to the imported folder.
    pub excluded_metadata: Vec<String>,
}

/// Imports a source ZIP archive into a new project folder.
///
/// The archive is fully validated, staged beside the destination, and published with an
/// exclusive rename. Parent traversal, absolute paths, symbolic links, special files, reserved
/// project metadata, case collisions, unsupported text encodings, and expansion bombs are
/// refused before anything is published.
pub fn import_source_zip(
    archive: &Path,
    destination: &Path,
    cancel: &AtomicBool,
) -> io::Result<ImportReport> {
    import_source_zip_with_limits(archive, destination, cancel, &ImportLimits::default())
}

/// Imports a source ZIP archive using explicit limits.
pub fn import_source_zip_with_limits(
    archive: &Path,
    destination: &Path,
    cancel: &AtomicBool,
    limits: &ImportLimits,
) -> io::Result<ImportReport> {
    importer::import_zip(archive, destination, cancel, limits)
}

/// Imports the current tree of an ordinary project folder into a new project folder.
///
/// The working tree is copied as it is now. Repository and OpenLaTeX metadata (`.git`,
/// `.openlatex`) is excluded and reported separately; symbolic links, hard links, devices, and
/// sockets are refused instead of being followed or silently dropped.
pub fn import_source_folder(
    source: &Path,
    destination: &Path,
    cancel: &AtomicBool,
) -> io::Result<ImportReport> {
    import_source_folder_with_limits(source, destination, cancel, &ImportLimits::default())
}

/// Imports the current tree of a project folder using explicit limits.
pub fn import_source_folder_with_limits(
    source: &Path,
    destination: &Path,
    cancel: &AtomicBool,
    limits: &ImportLimits,
) -> io::Result<ImportReport> {
    importer::import_folder(source, destination, cancel, limits)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod importer {
    use super::{ImportLimits, ImportReport};
    use std::{
        collections::{BTreeSet, HashMap, HashSet},
        ffi::{CStr, CString, OsStr, OsString},
        fs::{self, File, Permissions},
        io::{self, Read, Write},
        os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        os::unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{MetadataExt, PermissionsExt},
        },
        path::{Component, Path, PathBuf},
        sync::atomic::{AtomicBool, Ordering},
    };
    use zip::{ZipArchive, read::ZipFile};

    const STAGING_PREFIX: &str = ".openlatex-import-";
    const STAGED_ROOT: &str = "project";
    const COPY_BUFFER_BYTES: usize = 64 * 1024;
    const DEFAULT_FILE_MODE: u32 = 0o644;
    const DEFAULT_DIRECTORY_MODE: u32 = 0o755;
    const MAX_COMPONENT_BYTES: usize = 255;
    const NEW_FILE_MODE: libc::mode_t = 0o600;
    const NEW_DIRECTORY_MODE: libc::mode_t = 0o700;
    const TEXT_EXTENSIONS: [&str; 6] = ["tex", "bib", "sty", "cls", "bst", "txt"];
    const MODE_FILE_TYPE_MASK: u32 = 0o17_0000;
    const MODE_REGULAR_FILE: u32 = 0o10_0000;
    const MODE_DIRECTORY: u32 = 0o4_0000;
    const MODE_SYMLINK: u32 = 0o12_0000;
    const DOCUMENT_CLASS: &[u8] = b"\\documentclass";
    const BEGIN_DOCUMENT: &[u8] = b"\\begin{document}";

    pub(super) fn import_zip(
        archive: &Path,
        destination: &Path,
        cancel: &AtomicBool,
        limits: &ImportLimits,
    ) -> io::Result<ImportReport> {
        ensure_not_cancelled(cancel)?;
        let layout = DestinationLayout::prepare(destination)?;
        let file = File::open(archive).map_err(|error| {
            context(
                error,
                format!(
                    "The ZIP archive could not be opened: {}.",
                    archive.display()
                ),
            )
        })?;
        let mut archive = ZipArchive::new(file).map_err(zip_error)?;
        archive.validate_header_consistency().map_err(zip_error)?;
        let plans = plan_archive(&mut archive, limits, cancel)?;

        let stage = Stage::create(&layout.parent_path)?;
        let stager = Stager::new(stage.root())?;
        let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
        let mut bytes = 0u64;
        let mut files = 0u64;
        let mut tex_files = Vec::new();
        for plan in &plans {
            ensure_not_cancelled(cancel)?;
            match plan.kind {
                PlannedKind::Directory => {
                    let directory = stager.directory(&plan.relative)?;
                    set_fd_mode(directory.as_fd(), plan.mode)?;
                }
                PlannedKind::File => {
                    let mut entry = archive.by_index(plan.index).map_err(zip_error)?;
                    write_archive_entry(
                        &mut entry,
                        &stager,
                        plan,
                        limits,
                        cancel,
                        &mut buffer,
                        &mut bytes,
                    )?;
                    files += 1;
                    if is_tex_file(&plan.relative) {
                        tex_files.push(plan.relative.clone());
                    }
                }
            }
        }

        let root_candidates = root_candidates(&tex_files, stager.path(), cancel)?;
        fs::set_permissions(
            stager.path(),
            Permissions::from_mode(DEFAULT_DIRECTORY_MODE),
        )?;
        stage.publish(&layout)?;
        Ok(ImportReport {
            files,
            bytes,
            root_candidates,
            excluded_metadata: Vec::new(),
        })
    }

    pub(super) fn import_folder(
        source: &Path,
        destination: &Path,
        cancel: &AtomicBool,
        limits: &ImportLimits,
    ) -> io::Result<ImportReport> {
        ensure_not_cancelled(cancel)?;
        let metadata = fs::symlink_metadata(source)?;
        if metadata.file_type().is_symlink() {
            return Err(permission_denied(format!(
                "The selected folder is a symbolic link: {}. Choose the folder it points to.",
                source.display()
            )));
        }
        if !metadata.is_dir() {
            return Err(invalid_input(format!(
                "Choose a project folder to import, not a file: {}.",
                source.display()
            )));
        }
        let root_mode = permission_bits(metadata.mode()) | 0o700;
        let source = source.canonicalize()?;
        let layout = DestinationLayout::prepare(destination)?;
        if layout.path.starts_with(&source) {
            return Err(invalid_input(format!(
                "The destination {} is inside the folder being imported. Choose a folder outside {}.",
                layout.path.display(),
                source.display()
            )));
        }

        let source_root = open_directory(&source)?;
        let stage = Stage::create(&layout.parent_path)?;
        let stager = Stager::new(stage.root())?;
        let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
        let mut folder = FolderCopy::new(&stager, limits, cancel);
        folder.walk(source_root.as_fd(), "", &mut buffer)?;

        fs::set_permissions(stager.path(), Permissions::from_mode(root_mode))?;
        let root_candidates = root_candidates(&folder.tex_files, stager.path(), cancel)?;
        stage.publish(&layout)?;
        Ok(ImportReport {
            files: folder.files,
            bytes: folder.bytes,
            root_candidates,
            excluded_metadata: folder.excluded.into_iter().collect(),
        })
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PlannedKind {
        File,
        Directory,
    }

    struct PlannedEntry {
        index: usize,
        relative: String,
        kind: PlannedKind,
        mode: u32,
        declared_size: u64,
    }

    fn plan_archive(
        archive: &mut ZipArchive<File>,
        limits: &ImportLimits,
        cancel: &AtomicBool,
    ) -> io::Result<Vec<PlannedEntry>> {
        let count = archive.len();
        if count as u64 > limits.max_entries {
            return Err(invalid_data(format!(
                "The ZIP archive has {count} entries, more than the {} entry import limit.",
                limits.max_entries
            )));
        }
        let mut plans = Vec::with_capacity(count);
        let mut names = NameIndex::new();
        let mut declared_total = 0u64;
        for index in 0..count {
            ensure_not_cancelled(cancel)?;
            let entry = archive.by_index(index).map_err(zip_error)?;
            let name = std::str::from_utf8(entry.name_raw()).map_err(|_| {
                invalid_data(format!(
                    "The ZIP archive contains an entry whose name is not valid UTF-8: {}. Create the archive with UTF-8 file names.",
                    String::from_utf8_lossy(entry.name_raw())
                ))
            })?;
            if entry.encrypted() {
                return Err(unsupported(format!(
                    "{name} is encrypted. Password-protected archives cannot be imported."
                )));
            }
            let mode = entry.unix_mode();
            let directory = entry.is_dir()
                || mode.is_some_and(|mode| mode & MODE_FILE_TYPE_MASK == MODE_DIRECTORY);
            let relative = entry_path(name, directory, limits)?;
            names.insert(&relative)?;

            if directory {
                plans.push(PlannedEntry {
                    index,
                    relative,
                    kind: PlannedKind::Directory,
                    mode: (mode.unwrap_or(DEFAULT_DIRECTORY_MODE) & 0o777) | 0o700,
                    declared_size: 0,
                });
                continue;
            }

            if let Some(mode) = mode {
                let kind = mode & MODE_FILE_TYPE_MASK;
                if kind == MODE_SYMLINK {
                    return Err(unsupported(format!(
                        "{name} is a symbolic link. Symbolic links cannot be imported."
                    )));
                }
                if kind != 0 && kind != MODE_REGULAR_FILE {
                    return Err(unsupported(format!(
                        "{name} is not a regular file or folder and cannot be imported."
                    )));
                }
            }

            let size = entry.size();
            if size > limits.max_file_bytes {
                return Err(invalid_data(format!(
                    "{name} is {size} bytes, more than the {} byte per-file import limit.",
                    limits.max_file_bytes
                )));
            }
            let compressed = entry.compressed_size();
            if size > 0
                && (compressed == 0
                    || size > compressed.saturating_mul(limits.max_compression_ratio))
            {
                return Err(invalid_data(format!(
                    "{name} expands more than the {}:1 compression limit. Refusing a decompression bomb.",
                    limits.max_compression_ratio
                )));
            }
            declared_total = declared_total.checked_add(size).ok_or_else(|| {
                invalid_data("The ZIP archive declares an impossible size.".to_owned())
            })?;
            if declared_total > limits.max_total_bytes {
                return Err(invalid_data(format!(
                    "The ZIP archive expands beyond the {} byte import limit.",
                    limits.max_total_bytes
                )));
            }

            plans.push(PlannedEntry {
                index,
                relative,
                kind: PlannedKind::File,
                mode: (mode.unwrap_or(DEFAULT_FILE_MODE) & 0o777) | 0o600,
                declared_size: size,
            });
        }
        check_ancestor_conflicts(&plans)?;
        Ok(plans)
    }

    fn write_archive_entry(
        entry: &mut ZipFile<'_, File>,
        stager: &Stager,
        plan: &PlannedEntry,
        limits: &ImportLimits,
        cancel: &AtomicBool,
        buffer: &mut [u8],
        total: &mut u64,
    ) -> io::Result<()> {
        let validate_text = is_text_file(&plan.relative);
        let mut destination = stager.create_file(&plan.relative)?;
        let mut encoding = Utf8Check::default();
        let mut written = 0u64;
        loop {
            ensure_not_cancelled(cancel)?;
            let read = entry.read(buffer)?;
            if read == 0 {
                break;
            }
            written += read as u64;
            if written > limits.max_file_bytes {
                return Err(invalid_data(format!(
                    "{} expands beyond the {} byte per-file import limit.",
                    plan.relative, limits.max_file_bytes
                )));
            }
            *total += read as u64;
            if *total > limits.max_total_bytes {
                return Err(invalid_data(format!(
                    "The ZIP archive expands beyond the {} byte import limit.",
                    limits.max_total_bytes
                )));
            }
            if validate_text {
                for &byte in &buffer[..read] {
                    if !encoding.push(byte) {
                        return Err(unsupported_encoding(&plan.relative));
                    }
                }
            }
            destination.write_all(&buffer[..read])?;
        }
        if validate_text && !encoding.finish() {
            return Err(unsupported_encoding(&plan.relative));
        }
        if written != plan.declared_size {
            return Err(invalid_data(format!(
                "{} does not match the size recorded in the ZIP archive. The archive may be damaged.",
                plan.relative
            )));
        }
        set_fd_mode(destination.as_fd(), plan.mode)?;
        Ok(())
    }

    struct FolderCopy<'a> {
        stager: &'a Stager,
        limits: &'a ImportLimits,
        cancel: &'a AtomicBool,
        names: NameIndex,
        entries: u64,
        files: u64,
        bytes: u64,
        excluded: BTreeSet<String>,
        tex_files: Vec<String>,
    }

    impl<'a> FolderCopy<'a> {
        fn new(stager: &'a Stager, limits: &'a ImportLimits, cancel: &'a AtomicBool) -> Self {
            Self {
                stager,
                limits,
                cancel,
                names: NameIndex::new(),
                entries: 0,
                files: 0,
                bytes: 0,
                excluded: BTreeSet::new(),
                tex_files: Vec::new(),
            }
        }

        fn walk(
            &mut self,
            directory: BorrowedFd,
            prefix: &str,
            buffer: &mut [u8],
        ) -> io::Result<()> {
            ensure_not_cancelled(self.cancel)?;
            let mut names = read_directory_names(directory)?;
            names.sort();
            for name in names {
                ensure_not_cancelled(self.cancel)?;
                let file_name = name.to_str().ok_or_else(|| {
                    invalid_data(format!(
                        "The folder contains a name that is not valid UTF-8: {}.",
                        name.to_string_lossy()
                    ))
                })?;
                if is_metadata_name(file_name) {
                    self.excluded.insert(join_relative(prefix, file_name));
                    continue;
                }
                self.entries += 1;
                if self.entries > self.limits.max_entries {
                    return Err(invalid_data(format!(
                        "The folder contains more than the {} entry import limit.",
                        self.limits.max_entries
                    )));
                }
                let relative = join_relative(prefix, file_name);
                if relative.split('/').count() > self.limits.max_path_depth {
                    return Err(invalid_data(format!(
                        "{relative} is nested deeper than the {} level import limit.",
                        self.limits.max_path_depth
                    )));
                }
                let stat = stat_child(directory, &name)?;
                let kind = stat.st_mode & libc::S_IFMT;

                if kind == libc::S_IFDIR {
                    self.names.insert(&relative)?;
                    let child = open_child_directory(directory, &name)?;
                    verify_identity(child.as_fd(), &stat, &relative)?;
                    {
                        let staged = self.stager.directory(&relative)?;
                        set_fd_mode(
                            staged.as_fd(),
                            permission_bits(u32::from(stat.st_mode)) | 0o700,
                        )?;
                    }
                    self.walk(child.as_fd(), &relative, buffer)?;
                    continue;
                }
                if kind == libc::S_IFLNK {
                    return Err(unsupported(format!(
                        "{relative} is a symbolic link. Symbolic links are not followed when importing a folder."
                    )));
                }
                if kind != libc::S_IFREG {
                    return Err(unsupported(format!(
                        "{relative} is not a regular file or folder and cannot be imported."
                    )));
                }

                let mut source = open_child_file(directory, &name)?;
                let actual = fstat(source.as_fd())?;
                if actual.st_mode & libc::S_IFMT != libc::S_IFREG
                    || actual.st_dev != stat.st_dev
                    || actual.st_ino != stat.st_ino
                {
                    return Err(invalid_data(format!(
                        "{relative} changed while it was being imported. Try the import again."
                    )));
                }
                if actual.st_nlink > 1 {
                    return Err(unsupported(format!(
                        "{relative} is a hard link. Copy the file into the folder and import the copy."
                    )));
                }
                let size = u64::try_from(actual.st_size).unwrap_or(0);
                if size > self.limits.max_file_bytes {
                    return Err(invalid_data(format!(
                        "{relative} is larger than the {} byte per-file import limit.",
                        self.limits.max_file_bytes
                    )));
                }
                self.names.insert(&relative)?;
                let mut destination = self.stager.create_file(&relative)?;
                let written = self.copy_file(
                    &mut source,
                    &mut destination,
                    &relative,
                    is_text_file(&relative),
                    buffer,
                )?;
                if written != size {
                    return Err(invalid_data(format!(
                        "{relative} changed while it was being imported. Try the import again."
                    )));
                }
                self.files += 1;
                set_fd_mode(
                    destination.as_fd(),
                    permission_bits(u32::from(actual.st_mode)) | 0o600,
                )?;
                if is_tex_file(&relative) {
                    self.tex_files.push(relative);
                }
            }
            Ok(())
        }

        fn copy_file(
            &mut self,
            source: &mut File,
            destination: &mut File,
            relative: &str,
            validate_text: bool,
            buffer: &mut [u8],
        ) -> io::Result<u64> {
            let mut encoding = Utf8Check::default();
            let mut written = 0u64;
            loop {
                ensure_not_cancelled(self.cancel)?;
                let read = source.read(buffer)?;
                if read == 0 {
                    break;
                }
                written += read as u64;
                if written > self.limits.max_file_bytes {
                    return Err(invalid_data(format!(
                        "{relative} grew beyond the {} byte per-file import limit while it was copied.",
                        self.limits.max_file_bytes
                    )));
                }
                self.bytes += read as u64;
                if self.bytes > self.limits.max_total_bytes {
                    return Err(invalid_data(format!(
                        "The folder expands beyond the {} byte import limit.",
                        self.limits.max_total_bytes
                    )));
                }
                if validate_text {
                    for &byte in &buffer[..read] {
                        if !encoding.push(byte) {
                            return Err(unsupported_encoding(relative));
                        }
                    }
                }
                destination.write_all(&buffer[..read])?;
            }
            if validate_text && !encoding.finish() {
                return Err(unsupported_encoding(relative));
            }
            Ok(written)
        }
    }

    struct NameIndex {
        folded: HashMap<String, String>,
    }

    impl NameIndex {
        fn new() -> Self {
            Self {
                folded: HashMap::new(),
            }
        }

        fn insert(&mut self, relative: &str) -> io::Result<()> {
            let folded = fold_path(relative);
            if let Some(existing) = self.folded.get(&folded) {
                return Err(invalid_data(format!(
                    "Two entries collide on a case-insensitive filesystem: {existing} and {relative}."
                )));
            }
            self.folded.insert(folded, relative.to_owned());
            Ok(())
        }
    }

    fn fold_path(relative: &str) -> String {
        relative
            .split('/')
            .map(str::to_lowercase)
            .collect::<Vec<_>>()
            .join("/")
    }

    fn check_ancestor_conflicts(plans: &[PlannedEntry]) -> io::Result<()> {
        let files: HashSet<&str> = plans
            .iter()
            .filter(|plan| plan.kind == PlannedKind::File)
            .map(|plan| plan.relative.as_str())
            .collect();
        for plan in plans {
            let mut start = 0;
            while let Some(position) = plan.relative[start..].find('/') {
                let ancestor = &plan.relative[..start + position];
                if files.contains(ancestor) {
                    return Err(invalid_data(format!(
                        "The archive uses {ancestor} as both a file and a folder."
                    )));
                }
                start += position + 1;
            }
        }
        Ok(())
    }

    fn entry_path(name: &str, directory: bool, limits: &ImportLimits) -> io::Result<String> {
        let trimmed = if directory {
            name.strip_suffix('/').unwrap_or(name)
        } else {
            name
        };
        if trimmed.is_empty() {
            return Err(invalid_data(format!(
                "The ZIP archive contains an entry with an empty path: {name}"
            )));
        }
        if name.starts_with('/') {
            return Err(invalid_data(format!(
                "The ZIP archive contains an absolute path: {name}"
            )));
        }
        if name.contains('\\') {
            return Err(invalid_data(format!(
                "The ZIP archive contains a Windows path separator: {name}"
            )));
        }
        if name.bytes().any(|byte| byte < 0x20 || byte == 0x7F) {
            return Err(invalid_data(format!(
                "The ZIP archive contains a control character in an entry name: {}",
                name.escape_debug()
            )));
        }
        let mut depth = 0;
        for component in trimmed.split('/') {
            if component.is_empty() {
                return Err(invalid_data(format!(
                    "The ZIP archive contains an entry with an empty path component: {name}"
                )));
            }
            if component == "." || component == ".." {
                return Err(invalid_data(format!(
                    "The ZIP archive contains a relative path component: {name}"
                )));
            }
            if component.contains(':') {
                return Err(invalid_data(format!(
                    "The ZIP archive contains a drive or volume reference in an entry name: {name}"
                )));
            }
            if is_metadata_name(component) {
                return Err(invalid_data(format!(
                    "The ZIP archive contains {name}, which would replace project or repository metadata. Export the source files without Git or OpenLaTeX history."
                )));
            }
            if component.len() > MAX_COMPONENT_BYTES {
                return Err(invalid_data(format!(
                    "The ZIP archive contains a file name longer than {MAX_COMPONENT_BYTES} bytes: {name}"
                )));
            }
            depth += 1;
        }
        if depth > limits.max_path_depth {
            return Err(invalid_data(format!(
                "{name} is nested deeper than the {} level import limit.",
                limits.max_path_depth
            )));
        }
        Ok(trimmed.to_owned())
    }

    struct DestinationLayout {
        parent: OwnedFd,
        parent_path: PathBuf,
        name: String,
        path: PathBuf,
    }

    impl DestinationLayout {
        fn prepare(destination: &Path) -> io::Result<Self> {
            for component in destination.components() {
                if !matches!(component, Component::Normal(_) | Component::RootDir) {
                    return Err(invalid_input(format!(
                        "Choose a destination folder path without '.' or '..' components: {}.",
                        destination.display()
                    )));
                }
            }
            let name = destination
                .file_name()
                .ok_or_else(|| {
                    invalid_input(format!(
                        "Choose a folder name for the imported project: {}.",
                        destination.display()
                    ))
                })?
                .to_str()
                .ok_or_else(|| {
                    invalid_data("The destination folder name is not valid UTF-8.".to_owned())
                })?
                .to_owned();
            if name.len() > MAX_COMPONENT_BYTES {
                return Err(invalid_input(format!(
                    "The destination folder name is longer than {MAX_COMPONENT_BYTES} bytes."
                )));
            }
            if is_metadata_name(&name) {
                return Err(invalid_input(format!(
                    "Choose a different destination folder name; {name} is reserved for project metadata."
                )));
            }
            let parent = match destination.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
                _ => PathBuf::from("."),
            };
            let parent_path = parent.canonicalize().map_err(|error| {
                context(
                    error,
                    format!(
                        "The folder that should contain the imported project is not available: {}.",
                        parent.display()
                    ),
                )
            })?;
            if !fs::metadata(&parent_path)?.is_dir() {
                return Err(invalid_input(format!(
                    "Choose a folder for the imported project: {}.",
                    parent_path.display()
                )));
            }
            let parent = open_directory(&parent_path)?;
            let path = parent_path.join(&name);
            match fs::symlink_metadata(&path) {
                Ok(_) => return Err(existing_destination(&path)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let _ = cstring(&name)?;
            Ok(Self {
                parent,
                parent_path,
                name,
                path,
            })
        }
    }

    struct Stage {
        directory: tempfile::TempDir,
        root: PathBuf,
    }

    impl Stage {
        fn create(parent: &Path) -> io::Result<Self> {
            let directory = tempfile::Builder::new()
                .prefix(STAGING_PREFIX)
                .tempdir_in(parent)
                .map_err(|error| {
                    context(
                        error,
                        format!(
                            "The imported project could not be staged inside {}.",
                            parent.display()
                        ),
                    )
                })?;
            let root = directory.path().join(STAGED_ROOT);
            fs::create_dir(&root)?;
            fs::set_permissions(&root, Permissions::from_mode(0o700))?;
            Ok(Self { directory, root })
        }

        fn root(&self) -> &Path {
            &self.root
        }

        fn publish(self, layout: &DestinationLayout) -> io::Result<()> {
            let parent = open_directory(self.directory.path())?;
            verify_directory_identity(layout.parent.as_fd(), &layout.parent_path)?;
            rename_exclusive(
                parent.as_fd(),
                &cstring(STAGED_ROOT)?,
                layout.parent.as_fd(),
                &cstring(&layout.name)?,
            )
            .map_err(|error| publish_error(error, &layout.path))
        }
    }

    struct Stager {
        path: PathBuf,
        handle: OwnedFd,
    }

    impl Stager {
        fn new(path: &Path) -> io::Result<Self> {
            let handle = open_directory(path)?;
            Ok(Self {
                path: path.to_path_buf(),
                handle,
            })
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn directory(&self, relative: &str) -> io::Result<OwnedFd> {
            let mut current = self.handle.try_clone()?;
            for component in relative
                .split('/')
                .filter(|component| !component.is_empty())
            {
                match open_child_directory(current.as_fd(), OsStr::new(component)) {
                    Ok(next) => current = next,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        mkdir_child(current.as_fd(), component)?;
                        let next = open_child_directory(current.as_fd(), OsStr::new(component))?;
                        set_fd_mode(next.as_fd(), DEFAULT_DIRECTORY_MODE)?;
                        current = next;
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(current)
        }

        fn create_file(&self, relative: &str) -> io::Result<File> {
            if relative.is_empty() {
                return Err(invalid_input("An entry has an empty path.".to_owned()));
            }
            match relative.rsplit_once('/') {
                Some((parents, name)) => {
                    let parent = self.directory(parents)?;
                    create_child_file(parent.as_fd(), OsStr::new(name))
                }
                None => {
                    let parent = self.directory("")?;
                    create_child_file(parent.as_fd(), OsStr::new(relative))
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn rename_exclusive(
        from_directory: BorrowedFd,
        from: &CStr,
        to_directory: BorrowedFd,
        to: &CStr,
    ) -> io::Result<()> {
        let result = unsafe {
            libc::renameatx_np(
                from_directory.as_raw_fd(),
                from.as_ptr(),
                to_directory.as_raw_fd(),
                to.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(target_os = "linux")]
    fn rename_exclusive(
        from_directory: BorrowedFd,
        from: &CStr,
        to_directory: BorrowedFd,
        to: &CStr,
    ) -> io::Result<()> {
        let result = unsafe {
            libc::renameat2(
                from_directory.as_raw_fd(),
                from.as_ptr(),
                to_directory.as_raw_fd(),
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn publish_error(error: io::Error, destination: &Path) -> io::Error {
        match error.raw_os_error() {
            Some(libc::EEXIST) | Some(libc::ENOTEMPTY) => existing_destination(destination),
            Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::ENOTSUP) => unsupported(format!(
                "This destination cannot receive an atomic, non-overwriting import. Choose a folder on a local volume. ({error})"
            )),
            _ => error,
        }
    }

    fn verify_directory_identity(fd: BorrowedFd, path: &Path) -> io::Result<()> {
        let pinned = fstat(fd)?;
        let current = stat_path(path)?;
        if current.st_mode & libc::S_IFMT != libc::S_IFDIR
            || pinned.st_dev != current.st_dev
            || pinned.st_ino != current.st_ino
        {
            return Err(permission_denied(format!(
                "The destination folder changed while the project was imported: {}. Try again.",
                path.display()
            )));
        }
        Ok(())
    }

    fn read_directory_names(directory: BorrowedFd) -> io::Result<Vec<OsString>> {
        struct Listing(*mut libc::DIR);

        impl Drop for Listing {
            fn drop(&mut self) {
                unsafe {
                    libc::closedir(self.0);
                }
            }
        }

        let duplicate = unsafe { libc::dup(directory.as_raw_fd()) };
        if duplicate < 0 {
            return Err(io::Error::last_os_error());
        }
        let listing = unsafe { libc::fdopendir(duplicate) };
        if listing.is_null() {
            let error = io::Error::last_os_error();
            unsafe {
                libc::close(duplicate);
            }
            return Err(error);
        }
        let listing = Listing(listing);
        let mut names = Vec::new();
        loop {
            unsafe {
                *errno_pointer() = 0;
            }
            let entry = unsafe { libc::readdir(listing.0) };
            if entry.is_null() {
                let code = unsafe { *errno_pointer() };
                if code == 0 {
                    break;
                }
                return Err(io::Error::from_raw_os_error(code));
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            let bytes = name.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            names.push(OsString::from_vec(bytes.to_vec()));
        }
        Ok(names)
    }

    #[cfg(target_os = "macos")]
    fn errno_pointer() -> *mut libc::c_int {
        unsafe { libc::__error() }
    }

    #[cfg(target_os = "linux")]
    fn errno_pointer() -> *mut libc::c_int {
        unsafe { __errno_location() }
    }

    #[cfg(target_os = "linux")]
    unsafe extern "C" {
        fn __errno_location() -> *mut libc::c_int;
    }

    fn stat_child(directory: BorrowedFd, name: &OsStr) -> io::Result<libc::stat> {
        stat_at(directory.as_raw_fd(), name)
    }

    fn fstat(fd: BorrowedFd) -> io::Result<libc::stat> {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let result = unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) };
        if result == 0 {
            Ok(stat)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn stat_path(path: &Path) -> io::Result<libc::stat> {
        stat_at(libc::AT_FDCWD, path.as_os_str())
    }

    fn stat_at(directory: libc::c_int, name: &OsStr) -> io::Result<libc::stat> {
        let name = cstring_os(name)?;
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::fstatat(
                directory,
                name.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result == 0 {
            Ok(stat)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn verify_identity(fd: BorrowedFd, expected: &libc::stat, relative: &str) -> io::Result<()> {
        let actual = fstat(fd)?;
        if actual.st_dev != expected.st_dev || actual.st_ino != expected.st_ino {
            return Err(invalid_data(format!(
                "{relative} changed while it was being imported. Try the import again."
            )));
        }
        Ok(())
    }

    fn open_directory(path: &Path) -> io::Result<OwnedFd> {
        let name = cstring_os(path.as_os_str())?;
        let fd = unsafe {
            libc::open(
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        wrap_descriptor(fd)
    }

    fn open_child_directory(parent: BorrowedFd, name: &OsStr) -> io::Result<OwnedFd> {
        let name = cstring_os(name)?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        wrap_descriptor(fd)
    }

    fn open_child_file(parent: BorrowedFd, name: &OsStr) -> io::Result<File> {
        let name = cstring_os(name)?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        Ok(File::from(wrap_descriptor(fd)?))
    }

    fn create_child_file(parent: BorrowedFd, name: &OsStr) -> io::Result<File> {
        let name = cstring_os(name)?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                libc::c_uint::from(NEW_FILE_MODE),
            )
        };
        if fd < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::AlreadyExists {
                return Err(invalid_data(format!(
                    "Another entry already uses the name {}.",
                    name.to_string_lossy()
                )));
            }
            return Err(error);
        }
        Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn mkdir_child(parent: BorrowedFd, component: &str) -> io::Result<()> {
        let name = cstring(component)?;
        let result =
            unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), NEW_DIRECTORY_MODE) };
        if result == 0 {
            Ok(())
        } else {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::AlreadyExists {
                Err(invalid_data(format!(
                    "Another entry already uses the name {component}."
                )))
            } else {
                Err(error)
            }
        }
    }

    fn wrap_descriptor(fd: libc::c_int) -> io::Result<OwnedFd> {
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    }

    fn set_fd_mode(fd: BorrowedFd, mode: u32) -> io::Result<()> {
        let mode = libc::mode_t::try_from(mode & 0o777).map_err(|_| {
            invalid_input("The file mode cannot be represented on this platform.".to_owned())
        })?;
        let result = unsafe { libc::fchmod(fd.as_raw_fd(), mode) };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn permission_bits(mode: u32) -> u32 {
        mode & 0o777
    }

    fn root_candidates(
        tex_files: &[String],
        root: &Path,
        cancel: &AtomicBool,
    ) -> io::Result<Vec<String>> {
        let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
        let mut marked = Vec::new();
        for relative in tex_files {
            ensure_not_cancelled(cancel)?;
            let mut file = File::open(root.join(relative))?;
            let mut scan = RootMarkerScan::default();
            loop {
                let read = file.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                for &byte in &buffer[..read] {
                    scan.push(byte);
                }
                ensure_not_cancelled(cancel)?;
            }
            if scan.found_document_class || scan.found_begin_document {
                marked.push(relative.clone());
            }
        }
        let mut candidates = if marked.is_empty() {
            tex_files.to_vec()
        } else {
            marked
        };
        candidates.sort();
        Ok(candidates)
    }

    #[derive(Default)]
    struct RootMarkerScan {
        backslashes: usize,
        comment: bool,
        document_class: usize,
        begin_document: usize,
        found_document_class: bool,
        found_begin_document: bool,
    }

    impl RootMarkerScan {
        fn push(&mut self, byte: u8) {
            if self.comment {
                if byte == b'\n' {
                    self.comment = false;
                }
                return;
            }
            if byte == b'%' && self.backslashes.is_multiple_of(2) {
                self.comment = true;
                self.backslashes = 0;
                self.document_class = 0;
                self.begin_document = 0;
                return;
            }
            if byte == b'\\' {
                self.backslashes += 1;
            } else {
                self.backslashes = 0;
            }
            self.document_class = advance_marker(DOCUMENT_CLASS, self.document_class, byte);
            if self.document_class == DOCUMENT_CLASS.len() {
                self.found_document_class = true;
                self.document_class = 0;
            }
            self.begin_document = advance_marker(BEGIN_DOCUMENT, self.begin_document, byte);
            if self.begin_document == BEGIN_DOCUMENT.len() {
                self.found_begin_document = true;
                self.begin_document = 0;
            }
        }
    }

    fn advance_marker(marker: &[u8], matched: usize, byte: u8) -> usize {
        if matched < marker.len() && marker[matched] == byte {
            matched + 1
        } else if marker[0] == byte {
            1
        } else {
            0
        }
    }

    struct Utf8Check {
        remaining: u8,
        low: u8,
        high: u8,
    }

    impl Default for Utf8Check {
        fn default() -> Self {
            Self {
                remaining: 0,
                low: 0x80,
                high: 0xBF,
            }
        }
    }

    impl Utf8Check {
        fn push(&mut self, byte: u8) -> bool {
            if self.remaining == 0 {
                match byte {
                    0x00..=0x7F => true,
                    0xC2..=0xDF => {
                        self.begin(1, 0x80, 0xBF);
                        true
                    }
                    0xE0 => {
                        self.begin(2, 0xA0, 0xBF);
                        true
                    }
                    0xE1..=0xEC | 0xEE..=0xEF => {
                        self.begin(2, 0x80, 0xBF);
                        true
                    }
                    0xED => {
                        self.begin(2, 0x80, 0x9F);
                        true
                    }
                    0xF0 => {
                        self.begin(3, 0x90, 0xBF);
                        true
                    }
                    0xF1..=0xF3 => {
                        self.begin(3, 0x80, 0xBF);
                        true
                    }
                    0xF4 => {
                        self.begin(3, 0x80, 0x8F);
                        true
                    }
                    _ => false,
                }
            } else if byte < self.low || byte > self.high {
                false
            } else {
                self.remaining -= 1;
                self.low = 0x80;
                self.high = 0xBF;
                true
            }
        }

        fn begin(&mut self, remaining: u8, low: u8, high: u8) {
            self.remaining = remaining;
            self.low = low;
            self.high = high;
        }

        fn finish(&self) -> bool {
            self.remaining == 0
        }
    }

    fn is_text_file(relative: &str) -> bool {
        Path::new(relative)
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|extension| {
                TEXT_EXTENSIONS
                    .iter()
                    .any(|candidate| extension.eq_ignore_ascii_case(candidate))
            })
    }

    fn is_tex_file(relative: &str) -> bool {
        Path::new(relative)
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|extension| extension.eq_ignore_ascii_case("tex"))
    }

    fn is_metadata_name(name: &str) -> bool {
        name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".openlatex")
    }

    fn join_relative(prefix: &str, name: &str) -> String {
        if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        }
    }

    fn ensure_not_cancelled(cancel: &AtomicBool) -> io::Result<()> {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "The import was cancelled.",
            ));
        }
        Ok(())
    }

    fn zip_error(error: zip::result::ZipError) -> io::Error {
        use zip::result::ZipError;

        match error {
            ZipError::Io(inner) => io::Error::new(
                inner.kind(),
                format!("The ZIP archive could not be read: {inner}"),
            ),
            ZipError::InvalidArchive(message) => invalid_data(format!(
                "The ZIP archive is inconsistent or damaged: {message}."
            )),
            ZipError::UnsupportedArchive(message) => unsupported(format!(
                "The ZIP archive uses a feature that cannot be imported: {message}."
            )),
            ZipError::FileNotFound => invalid_data(
                "The ZIP archive is missing an entry listed in its index.".to_owned(),
            ),
            ZipError::InvalidPassword => unsupported(
                "The ZIP archive contains encrypted entries. Password-protected archives cannot be imported."
                    .to_owned(),
            ),
            ZipError::CompressionMethodNotSupported(method) => unsupported(format!(
                "The ZIP archive uses compression method {method}, which cannot be imported."
            )),
            other => invalid_data(format!("The ZIP archive cannot be imported: {other}.")),
        }
    }

    fn unsupported_encoding(relative: &str) -> io::Error {
        unsupported(format!(
            "{relative} is not valid UTF-8 text. Convert it to UTF-8 before importing; other encodings are not converted automatically."
        ))
    }

    fn context(error: io::Error, message: String) -> io::Error {
        io::Error::new(error.kind(), format!("{message} ({error})"))
    }

    fn invalid_data(message: String) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, message)
    }

    fn invalid_input(message: String) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, message)
    }

    fn unsupported(message: String) -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, message)
    }

    fn permission_denied(message: String) -> io::Error {
        io::Error::new(io::ErrorKind::PermissionDenied, message)
    }

    fn existing_destination(path: &Path) -> io::Error {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "A project already exists at {}. Existing folders are never overwritten; choose a different name.",
                path.display()
            ),
        )
    }

    fn cstring(value: &str) -> io::Result<CString> {
        CString::new(value.as_bytes()).map_err(|_| {
            invalid_data("A file name contains a NUL byte and cannot be used.".to_owned())
        })
    }

    fn cstring_os(value: &OsStr) -> io::Result<CString> {
        CString::new(value.as_bytes())
            .map_err(|_| invalid_data("A path contains a NUL byte and cannot be used.".to_owned()))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod importer {
    use super::{ImportLimits, ImportReport};
    use std::{io, path::Path, sync::atomic::AtomicBool};

    pub(super) fn import_zip(
        _archive: &Path,
        _destination: &Path,
        _cancel: &AtomicBool,
        _limits: &ImportLimits,
    ) -> io::Result<ImportReport> {
        Err(unsupported_platform())
    }

    pub(super) fn import_folder(
        _source: &Path,
        _destination: &Path,
        _cancel: &AtomicBool,
        _limits: &ImportLimits,
    ) -> io::Result<ImportReport> {
        Err(unsupported_platform())
    }

    fn unsupported_platform() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "Project import is implemented for macOS and Linux only.",
        )
    }
}
