use super::{
    History, Revision, SnapshotDirectory, SnapshotFile, invalid_data, is_reserved_component,
    validate_path,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use tempfile::Builder;
use zip::{CompressionMethod, DateTime, System, ZipArchive, ZipWriter, write::SimpleFileOptions};

const STAGING_PREFIX: &str = ".openlatex-export-";
const BUFFER_SIZE: usize = 65536;
const BUILD_PRODUCT_SUFFIXES: &[&str] = &[
    "aux",
    "bcf",
    "blg",
    "fdb_latexmk",
    "fls",
    "log",
    "out",
    "pdf",
    "run.xml",
    "synctex.gz",
    "toc",
];
const SOURCE_DOCUMENT_EXTENSIONS: &[&str] = &["bib", "bst", "cls", "ltx", "sty", "tex"];

impl History {
    pub fn export_source_zip(
        &self,
        revision: i64,
        destination: &Path,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        self.require_same_root()?;
        require_active(cancel)?;
        let revision = self.revision(revision)?;
        let plan = SourcePlan::new(&revision)?;
        let destination = export_destination(&self.root, destination)?;
        let parent_path = destination
            .parent()
            .ok_or_else(|| invalid_data("A source archive requires a destination folder."))?;
        let parent = File::open(parent_path)?;
        require_same_directory(&parent, parent_path)?;
        reject_referenced_build_products(self, &plan, cancel)?;
        let mut staging = Builder::new()
            .prefix(STAGING_PREFIX)
            .suffix(".zip")
            .tempfile_in(parent_path)?;
        {
            let mut archive = ZipWriter::new(staging.as_file_mut());
            write_source_archive(&mut archive, &plan, self, cancel)?;
            let file = archive.finish().map_err(io::Error::from)?;
            file.sync_all()?;
        }
        verify_archive(staging.path(), &plan)?;
        self.require_same_root()?;
        require_same_directory(&parent, parent_path)?;
        require_active(cancel)?;
        if let Err(error) = staging.persist_noclobber(&destination) {
            return Err(error.error);
        }
        parent.sync_all().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "The source archive was published at {}, but its folder durability could not be confirmed: {error}. Inspect that archive before retrying.",
                    destination.display()
                ),
            )
        })
    }
}

fn write_source_archive<W: Write + Seek>(
    archive: &mut ZipWriter<W>,
    plan: &SourcePlan,
    history: &History,
    cancel: &AtomicBool,
) -> io::Result<()> {
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .system(System::Unix)
        .last_modified_time(DateTime::default());
    for directory in &plan.directories {
        require_active(cancel)?;
        archive
            .add_directory(
                directory.path.as_str(),
                options.unix_permissions(directory.mode),
            )
            .map_err(io::Error::from)?;
    }
    for file in &plan.files {
        require_active(cancel)?;
        let mut object = history.open_object_for_streaming(&file.object)?;
        let length = object.metadata()?.len();
        archive
            .start_file(
                file.path.as_str(),
                options
                    .unix_permissions(file.mode)
                    .large_file(length > u32::MAX as u64),
            )
            .map_err(io::Error::from)?;
        stream_object(&mut object, archive, &file.object, cancel)?;
    }
    Ok(())
}

fn stream_object<W: Write>(
    object: &mut File,
    archive: &mut W,
    expected: &str,
    cancel: &AtomicBool,
) -> io::Result<()> {
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; BUFFER_SIZE];
    loop {
        require_active(cancel)?;
        let count = object.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        archive.write_all(&buffer[..count])?;
    }
    if format!("{:x}", digest.finalize()) != expected {
        return Err(invalid_data(
            "A history object changed while the source archive was written.",
        ));
    }
    Ok(())
}

fn verify_archive(path: &Path, plan: &SourcePlan) -> io::Result<()> {
    let mut archive = ZipArchive::new(File::open(path)?).map_err(io::Error::from)?;
    let mut expected = BTreeSet::new();
    for directory in &plan.directories {
        expected.insert(format!("{}/", directory.path));
    }
    for file in &plan.files {
        expected.insert(file.path.clone());
    }
    if archive.len() != expected.len() {
        return Err(invalid_data("The prepared source archive is incomplete."));
    }
    let mut observed = BTreeSet::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(io::Error::from)?;
        let name = entry.name().map_err(io::Error::from)?.into_owned();
        if !observed.insert(name) {
            return Err(invalid_data(
                "The prepared source archive contains duplicate entries.",
            ));
        }
    }
    if observed != expected {
        return Err(invalid_data(
            "The prepared source archive does not match the selected revision.",
        ));
    }
    Ok(())
}

fn reject_referenced_build_products(
    history: &History,
    plan: &SourcePlan,
    cancel: &AtomicBool,
) -> io::Result<()> {
    if plan.generated.is_empty() {
        return Ok(());
    }
    let mut products: BTreeMap<&str, &str> = BTreeMap::new();
    for product in &plan.generated {
        products.insert(product.path.as_str(), product.path.as_str());
        if let Some(name) = Path::new(&product.path)
            .file_name()
            .and_then(|name| name.to_str())
        {
            products.entry(name).or_insert(product.path.as_str());
        }
    }
    let needles: Vec<&str> = products.keys().copied().collect();
    for source in &plan.files {
        if !is_source_document(&source.path) {
            continue;
        }
        let Some(needle) = object_mentions(history, &source.object, &needles, cancel)? else {
            continue;
        };
        let product = products
            .get(needle.as_str())
            .copied()
            .unwrap_or(needle.as_str());
        return Err(invalid_data(format!(
            "{} references {product}, which the source archive omits as a build product of {}; remove the reference or rename the file, then export again.",
            source.path, plan.root_file
        )));
    }
    Ok(())
}

fn object_mentions(
    history: &History,
    object: &str,
    needles: &[&str],
    cancel: &AtomicBool,
) -> io::Result<Option<String>> {
    let longest = needles.iter().map(|needle| needle.len()).max().unwrap_or(0);
    if longest == 0 {
        return Ok(None);
    }
    if longest > BUFFER_SIZE {
        return Err(invalid_data(
            "A historical build-product path is too long to verify against source references.",
        ));
    }
    let mut file = history.open_object_for_streaming(object)?;
    let mut carry = vec![0_u8; longest - 1];
    let mut boundary = vec![0_u8; 2 * (longest - 1)];
    let mut carry_length = 0;
    let mut buffer = [0_u8; BUFFER_SIZE];
    loop {
        require_active(cancel)?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        for needle in needles {
            if contains(&buffer[..count], needle.as_bytes()) {
                return Ok(Some((*needle).to_owned()));
            }
        }
        if carry_length > 0 {
            let head = (longest - 1).min(count);
            boundary[..carry_length].copy_from_slice(&carry[..carry_length]);
            boundary[carry_length..carry_length + head].copy_from_slice(&buffer[..head]);
            let window = &boundary[..carry_length + head];
            for needle in needles {
                if contains(window, needle.as_bytes()) {
                    return Ok(Some((*needle).to_owned()));
                }
            }
        }
        let keep = (longest - 1).min(count);
        carry[..keep].copy_from_slice(&buffer[count - keep..count]);
        carry_length = keep;
    }
    Ok(None)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

struct SourcePlan<'a> {
    root_file: &'a str,
    directories: Vec<&'a SnapshotDirectory>,
    files: Vec<&'a SnapshotFile>,
    generated: Vec<&'a SnapshotFile>,
}

#[derive(PartialEq, Eq)]
enum EntryKind {
    Directory,
    File,
}

impl<'a> SourcePlan<'a> {
    fn new(revision: &'a Revision) -> io::Result<Self> {
        let root_file = revision.settings.root_file.as_str();
        if is_private_config(root_file) {
            return Err(invalid_data(
                "The recorded root file is a private configuration path; the source archive would omit it.",
            ));
        }
        let mut candidate_directories: Vec<&SnapshotDirectory> = Vec::new();
        let mut omitted: Vec<&str> = Vec::new();
        for directory in &revision.directories {
            validate_export_path(&directory.path)?;
            if is_private_config(&directory.path) {
                omitted.push(directory.path.as_str());
            } else {
                candidate_directories.push(directory);
            }
        }
        let mut files = Vec::new();
        let mut generated = Vec::new();
        for file in &revision.files {
            validate_export_path(&file.path)?;
            if is_private_config(&file.path) {
                omitted.push(file.path.as_str());
            } else if is_root_build_product(root_file, &file.path) {
                omitted.push(file.path.as_str());
                generated.push(file);
            } else {
                files.push(file);
            }
        }
        let mut directories = Vec::with_capacity(candidate_directories.len());
        for directory in candidate_directories {
            let path = &directory.path;
            let prefix = format!("{path}/");
            let retained = files.iter().any(|file| file.path.starts_with(&prefix));
            let removed = omitted
                .iter()
                .any(|omitted_path| omitted_path.starts_with(&prefix));
            if retained || !removed {
                directories.push(directory);
            }
        }
        {
            let mut kinds: BTreeMap<&str, EntryKind> = BTreeMap::new();
            let mut folded: BTreeMap<String, &str> = BTreeMap::new();
            for directory in &directories {
                record_path(
                    &mut kinds,
                    &mut folded,
                    &directory.path,
                    EntryKind::Directory,
                )?;
            }
            for file in &files {
                record_path(&mut kinds, &mut folded, &file.path, EntryKind::File)?;
            }
            for path in kinds.keys().copied() {
                for ancestor in Path::new(path).ancestors().skip(1) {
                    if let Some(ancestor) = ancestor.to_str()
                        && kinds.get(ancestor) == Some(&EntryKind::File)
                    {
                        return Err(invalid_data(format!(
                            "The selected revision stores {path} beneath the file {ancestor}."
                        )));
                    }
                }
            }
        }
        directories.sort_by(|left, right| left.path.cmp(&right.path));
        files.sort_by(|left, right| left.path.cmp(&right.path));
        generated.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(Self {
            root_file,
            directories,
            files,
            generated,
        })
    }
}

fn record_path<'a>(
    kinds: &mut BTreeMap<&'a str, EntryKind>,
    folded: &mut BTreeMap<String, &'a str>,
    path: &'a str,
    kind: EntryKind,
) -> io::Result<()> {
    if kinds.insert(path, kind).is_some() {
        return Err(invalid_data(format!(
            "The selected revision records {path} more than once."
        )));
    }
    if let Some(existing) = folded.insert(path.to_lowercase(), path)
        && existing != path
    {
        return Err(invalid_data(format!(
            "The selected revision contains {existing} and {path}, which differ only by case and would overwrite each other when extracted."
        )));
    }
    Ok(())
}

fn validate_export_path(path: &str) -> io::Result<()> {
    if path.contains('\\')
        || path.contains('\0')
        || path.ends_with('/')
        || path
            .split('/')
            .any(|component| component.is_empty() || component == "." || component == "..")
    {
        return Err(invalid_data(
            "A historical source path is not a portable relative archive path.",
        ));
    }
    validate_path(path)
}

fn is_private_config(path: &str) -> bool {
    let mut previous = "";
    for component in path.split('/') {
        if previous.eq_ignore_ascii_case(".config") && component.eq_ignore_ascii_case("gcloud") {
            return true;
        }
        if component.eq_ignore_ascii_case(".env")
            || component.eq_ignore_ascii_case(".ssh")
            || component.eq_ignore_ascii_case(".aws")
            || component.eq_ignore_ascii_case(".azure")
            || component.eq_ignore_ascii_case("id_rsa")
            || component.eq_ignore_ascii_case("id_ed25519")
            || component.eq_ignore_ascii_case("id_ecdsa")
            || component.eq_ignore_ascii_case("credentials.json")
            || component.eq_ignore_ascii_case("token.json")
        {
            return true;
        }
        if let Some(kind) = strip_ascii_prefix(component, ".env.")
            && !kind.eq_ignore_ascii_case("example")
            && !kind.eq_ignore_ascii_case("sample")
        {
            return true;
        }
        previous = component;
    }
    false
}

fn strip_ascii_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.as_bytes().get(..prefix.len())?;
    if !head.eq_ignore_ascii_case(prefix.as_bytes()) {
        return None;
    }
    value.get(prefix.len()..)
}

fn is_root_build_product(root_file: &str, path: &str) -> bool {
    let root = Path::new(root_file);
    let Some(stem) = root.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    if stem.is_empty() {
        return false;
    }
    let root_directory = root.parent().unwrap_or(Path::new(""));
    let candidate = Path::new(path);
    if candidate.parent().unwrap_or(Path::new("")) != root_directory {
        return false;
    }
    let Some(name) = candidate.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some(prefix) = name.get(..stem.len()) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case(stem) {
        return false;
    }
    let Some(suffix) = name
        .get(stem.len()..)
        .and_then(|rest| rest.strip_prefix('.'))
    else {
        return false;
    };
    BUILD_PRODUCT_SUFFIXES
        .iter()
        .any(|known| suffix.eq_ignore_ascii_case(known))
}

fn is_source_document(path: &str) -> bool {
    let Some(extension) = Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
    else {
        return false;
    };
    SOURCE_DOCUMENT_EXTENSIONS
        .iter()
        .any(|known| extension.eq_ignore_ascii_case(known))
}

fn export_destination(root: &Path, destination: &Path) -> io::Result<PathBuf> {
    let name = destination
        .file_name()
        .ok_or_else(|| invalid_data("A source archive requires a destination filename."))?;
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || is_reserved_component(name)
    {
        return Err(invalid_data(
            "The source archive destination name is reserved or invalid.",
        ));
    }
    let parent = destination.parent().unwrap_or(Path::new("."));
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let parent = parent.canonicalize()?;
    if !parent.is_dir() {
        return Err(invalid_data(
            "The source archive destination parent is not a folder.",
        ));
    }
    let destination = parent.join(name);
    if destination.starts_with(root) || root.starts_with(&destination) {
        return Err(invalid_data(
            "A source archive must be written outside the project tree.",
        ));
    }
    match destination.symlink_metadata() {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "The source archive destination already exists; choose a new name or move the existing file.",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(destination),
        Err(error) => Err(error),
    }
}

fn require_active(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "The source archive export was cancelled.",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn require_same_directory(opened: &File, path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let expected = opened.metadata()?;
    let actual = fs::symlink_metadata(path)?;
    if !actual.is_dir()
        || actual.file_type().is_symlink()
        || expected.dev() != actual.dev()
        || expected.ino() != actual.ino()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The source archive destination folder was replaced or moved while the archive was prepared.",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn require_same_directory(_opened: &File, _path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Source archive export requires qualified directory identity checks.",
    ))
}
