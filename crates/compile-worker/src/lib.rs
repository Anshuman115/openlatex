use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

mod ffi;
#[cfg(unix)]
mod supervisor;
#[cfg(test)]
mod tests;

pub const MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_LOG_BYTES: usize = 1024 * 1024;
pub const MAX_ARTIFACT_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_INPUT_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_FILES: usize = 8192;
pub const MAX_JOB_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    Pdflatex,
    Xelatex,
    Lualatex,
}
impl Engine {
    fn tool(&self) -> &'static str {
        match self {
            Self::Pdflatex => "pdflatex",
            Self::Xelatex => "xelatex",
            Self::Lualatex => "lualatex",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InputFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Request {
    pub schema_version: u32,
    pub build_id: String,
    pub runtime_id: String,
    pub engine: Engine,
    pub root: String,
    pub files: Vec<InputFile>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrustedContext {
    pub job_path: PathBuf,
    pub runtime_path: PathBuf,
    pub runtime_manifest_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RuntimeManifest {
    schema_version: u32,
    runtime_id: String,
    architecture: String,
    approved: bool,
    files: Vec<InputFile>,
    components: Vec<RuntimeComponent>,
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RuntimeComponent {
    name: String,
    version: String,
    license: String,
    source_sha256: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub path: String,
    pub media_type: String,
    pub size: u64,
    pub sha256: String,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Response {
    pub schema_version: u32,
    pub build_id: String,
    pub state: &'static str,
    pub error: Option<WorkerError>,
    pub logs: String,
    pub logs_truncated: bool,
    pub artifacts: Vec<Artifact>,
    pub containment_qualified: bool,
    pub resource_constraints: &'static str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerError {
    pub code: &'static str,
    pub message: String,
}
type Result<T, E = WorkerError> = std::result::Result<T, E>;
fn error(code: &'static str, message: impl Into<String>) -> WorkerError {
    WorkerError {
        code,
        message: message.into(),
    }
}
impl From<std::io::Error> for WorkerError {
    fn from(value: std::io::Error) -> Self {
        error("io", value.to_string())
    }
}

pub fn hex_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

pub fn validate_relative(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 1024
        || value.contains(['\\', ':'])
        || value.chars().any(char::is_control)
    {
        return Err(error(
            "invalidPath",
            "Source path is not an unambiguous relative UTF-8 path",
        ));
    }
    for part in value.split('/') {
        let lower = part.to_ascii_lowercase();
        if part.is_empty()
            || part.starts_with(['.', '-'])
            || part.len() > 255
            || matches!(lower.as_str(), "latexmkrc" | "desktop.ini" | "thumbs.db")
        {
            return Err(error(
                "invalidPath",
                "Hidden, private, traversing, or executable configuration paths are not compiler inputs",
            ));
        }
    }
    Ok(())
}

impl Request {
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != 1
            || !identifier(&self.build_id)
            || !identifier(&self.runtime_id)
            || self.files.is_empty()
            || self.files.len() > MAX_FILES
        {
            return Err(error(
                "invalidRequest",
                "Unsupported schema, identity, or input count",
            ));
        }
        validate_relative(&self.root)?;
        if !self.root.ends_with(".tex") {
            return Err(error("invalidRoot", "The root must be a .tex input"));
        }
        if self.root.contains(['"', '#', '%', '{', '}', '^', '~']) {
            return Err(error(
                "invalidRoot",
                "The root filename contains TeX command-line metacharacters unsupported by the fixed profile",
            ));
        }
        let mut total = 0_u64;
        let mut seen = BTreeSet::new();
        for file in &self.files {
            validate_relative(&file.path)?;
            total = total
                .checked_add(file.size)
                .ok_or_else(|| error("inputLimit", "Input size overflow"))?;
            if file.size > MAX_INPUT_BYTES
                || total > MAX_INPUT_BYTES
                || !valid_digest(&file.sha256)
                || !seen.insert(file.path.to_lowercase())
            {
                return Err(error(
                    "invalidManifest",
                    "Input manifest has duplicate paths, invalid hashes, or exceeds its byte budget",
                ));
            }
        }
        if !self.files.iter().any(|file| file.path == self.root) {
            return Err(error(
                "invalidRoot",
                "The root is absent from the input manifest",
            ));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn open_relative(root: &Path, relative: &str) -> Result<File> {
    use std::os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::OpenOptionsExt,
    };
    let mut directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)?;
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        let name = std::ffi::CString::new(part.as_bytes())
            .map_err(|_| error("invalidPath", "NUL in path"))?;
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | if parts.peek().is_some() {
                libc::O_DIRECTORY
            } else {
                libc::O_NONBLOCK
            };
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        directory = unsafe { File::from_raw_fd(fd) };
    }
    Ok(directory)
}
#[cfg(not(unix))]
fn open_relative(_root: &Path, _relative: &str) -> Result<File> {
    Err(error(
        "unsupportedPlatform",
        "Secure descriptor-relative staging requires Unix",
    ))
}

fn check_cancel(cancelled: Option<&AtomicBool>) -> Result<()> {
    if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(error("cancelled", "Build cancelled"));
    }
    Ok(())
}

fn digest_file(file: File, limit: u64) -> Result<(u64, String)> {
    digest_cancellable(file, limit, None)
}

fn digest_cancellable(
    mut file: File,
    limit: u64,
    cancelled: Option<&AtomicBool>,
) -> Result<(u64, String)> {
    let mut digest = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = [0_u8; 65536];
    loop {
        check_cancel(cancelled)?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        size = size
            .checked_add(count as u64)
            .ok_or_else(|| error("inputLimit", "File size overflow"))?;
        if size > limit {
            return Err(error("inputLimit", "File exceeds its declared size"));
        }
        digest.update(&buffer[..count]);
    }
    Ok((size, format!("{:x}", digest.finalize())))
}

fn inventory(
    root: &Path,
    prefix: &str,
    entries: &mut BTreeSet<String>,
    count: &mut usize,
    total: &mut u64,
) -> Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        *count += 1;
        if *count > MAX_FILES * 4 {
            return Err(error("outputLimit", "Directory entry budget exceeded"));
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| error("invalidPath", "Non-UTF-8 filesystem entry"))?;
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.is_dir() {
            if relative.split('/').count() > 32 {
                return Err(error("invalidPath", "Directory nesting limit exceeded"));
            }
            inventory(&entry.path(), &relative, entries, count, total)?;
        } else if metadata.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.nlink() != 1 {
                    return Err(error("unsafeEntry", "Hard-linked files are forbidden"));
                }
            }
            *total = total
                .checked_add(metadata.len())
                .ok_or_else(|| error("outputLimit", "Directory size overflow"))?;
            if *total > MAX_JOB_BYTES {
                return Err(error("outputLimit", "Job disk byte budget exceeded"));
            }
            entries.insert(relative);
        } else {
            return Err(error(
                "unsafeEntry",
                "Links and non-regular filesystem entries are forbidden",
            ));
        }
    }
    Ok(())
}

pub fn stage(source: &Path, job: &Path, request: &Request) -> Result<()> {
    stage_cancellable(source, job, request, None)
}

fn stage_cancellable(
    source: &Path,
    job: &Path,
    request: &Request,
    cancelled: Option<&AtomicBool>,
) -> Result<()> {
    check_cancel(cancelled)?;
    request.validate()?;
    let mut entries = BTreeSet::new();
    inventory(source, "", &mut entries, &mut 0, &mut 0)?;
    if entries != request.files.iter().map(|file| file.path.clone()).collect() {
        return Err(error(
            "manifestMismatch",
            "The staged folder must contain exactly the manifest's regular files",
        ));
    }
    let destination = job.join("input");
    fs::create_dir(&destination)?;
    for entry in &request.files {
        check_cancel(cancelled)?;
        let mut input = open_relative(source, &entry.path)?;
        let metadata = input.metadata()?;
        if !metadata.is_file() || metadata.len() != entry.size {
            return Err(error(
                "manifestMismatch",
                "Input kind or size differs from the frozen manifest",
            ));
        }
        let target = destination.join(&entry.path);
        fs::create_dir_all(
            target
                .parent()
                .ok_or_else(|| error("invalidPath", "Missing parent"))?,
        )?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?;
        let mut digest = Sha256::new();
        let mut count = 0_u64;
        let mut buffer = [0_u8; 65536];
        loop {
            check_cancel(cancelled)?;
            let size = input.read(&mut buffer)?;
            if size == 0 {
                break;
            }
            count += size as u64;
            if count > entry.size {
                return Err(error("manifestMismatch", "Input changed during copy"));
            }
            digest.update(&buffer[..size]);
            output.write_all(&buffer[..size])?;
        }
        if count != entry.size || format!("{:x}", digest.finalize()) != entry.sha256 {
            return Err(error(
                "manifestMismatch",
                "Input SHA-256 differs from the frozen manifest",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            output.set_permissions(fs::Permissions::from_mode(0o400))?;
        }
    }
    for name in ["output", "home", "tmp", "cache", "output/openlatex-cache"] {
        fs::create_dir(job.join(name))?;
    }
    for entry in &request.files {
        if let Some(parent) = Path::new(&entry.path).parent() {
            fs::create_dir_all(job.join("output").join(parent))?;
        }
    }
    Ok(())
}

fn verify_runtime(context: &TrustedContext, request: &Request, worker: &Worker) -> Result<PathBuf> {
    let runtime = fs::canonicalize(&context.runtime_path)?;
    if runtime != context.runtime_path || !valid_digest(&context.runtime_manifest_sha256) {
        return Err(error(
            "unsafeRuntime",
            "The trusted bundled runtime location or manifest digest is invalid",
        ));
    }
    let file = open_relative(&runtime, "compile-runtime.json")?;
    let mut bytes = Vec::new();
    file.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 16 * 1024 * 1024 || hex_digest(&bytes) != context.runtime_manifest_sha256 {
        return Err(error(
            "unsafeRuntime",
            "The bundled runtime manifest failed verification",
        ));
    }
    let manifest: RuntimeManifest =
        serde_json::from_slice(&bytes).map_err(|e| error("unsafeRuntime", e.to_string()))?;
    let architecture = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    };
    if manifest.schema_version != 1
        || !manifest.approved
        || manifest.runtime_id != request.runtime_id
        || manifest.architecture != architecture
        || manifest.components.is_empty()
        || manifest.files.len() > 200000
    {
        return Err(error(
            "unsafeRuntime",
            "The requested runtime is not the approved bundled architecture and inventory",
        ));
    }
    for component in &manifest.components {
        if component.name.is_empty()
            || component.version.is_empty()
            || component.license.is_empty()
            || !valid_digest(&component.source_sha256)
        {
            return Err(error(
                "unsafeRuntime",
                "Runtime component provenance is incomplete",
            ));
        }
    }
    let mut seen = BTreeSet::new();
    for entry in &manifest.files {
        check_cancel(Some(&worker.cancelled))?;
        validate_relative(&entry.path)?;
        if !seen.insert(entry.path.clone()) || !valid_digest(&entry.sha256) {
            return Err(error(
                "unsafeRuntime",
                "Runtime inventory contains duplicate or invalid entries",
            ));
        }
        let file = open_relative(&runtime, &entry.path)?;
        if !file.metadata()?.is_file() {
            return Err(error(
                "unsafeRuntime",
                "Runtime entries must be regular files",
            ));
        }
        let (size, hash) = digest_cancellable(file, entry.size, Some(&worker.cancelled))?;
        if size != entry.size || hash != entry.sha256 {
            return Err(error("unsafeRuntime", "Runtime file verification failed"));
        }
    }
    for tool in [
        "pdflatex",
        "xelatex",
        "lualatex",
        "bibtex",
        "makeindex",
        "perl",
        "biber",
        "xdvipdfmx",
    ] {
        if !seen.contains(&format!("bin/{tool}")) {
            return Err(error(
                "unsafeRuntime",
                format!("The complete owned runtime is missing {tool}"),
            ));
        }
    }
    Ok(runtime)
}

fn read_bounded(root: &Path, name: &str, limit: u64) -> Result<Vec<u8>> {
    let file = open_relative(root, name)?;
    if !file.metadata()?.is_file() {
        return Err(error("unsafeEntry", "A regular file is required"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(error(
            "outputLimit",
            "File exceeded its bounded read budget",
        ));
    }
    Ok(bytes)
}

fn read_log(path: &Path) -> Result<(String, bool)> {
    let mut bytes = Vec::new();
    let parent = path
        .parent()
        .ok_or_else(|| error("invalidPath", "Missing log parent"))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| error("invalidPath", "Invalid log name"))?;
    open_relative(parent, name)?
        .take(MAX_LOG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let truncated = bytes.len() > MAX_LOG_BYTES;
    bytes.truncate(MAX_LOG_BYTES);
    Ok((String::from_utf8_lossy(&bytes).into_owned(), truncated))
}

fn read_artifact(root: &Path, name: &str, media_type: &str) -> Result<(Artifact, Vec<u8>)> {
    let mut file = open_relative(root, name)?;
    if !file.metadata()?.is_file() || file.metadata()?.len() > MAX_ARTIFACT_BYTES {
        return Err(error(
            "outputLimit",
            "Artifact exceeds its regular-file byte limit",
        ));
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ARTIFACT_BYTES {
        return Err(error("outputLimit", "Artifact grew beyond its byte limit"));
    }
    if media_type == "application/pdf" && !bytes.starts_with(b"%PDF-") {
        return Err(error("invalidPdf", "The pipeline did not produce a PDF"));
    }
    Ok((
        Artifact {
            path: name.into(),
            media_type: media_type.into(),
            size: bytes.len() as u64,
            sha256: hex_digest(&bytes),
        },
        bytes,
    ))
}

fn validate_recorder(job: &Path, runtime: &Path, path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| error("invalidPath", "Missing recorder parent"))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| error("invalidPath", "Invalid recorder name"))?;
    let bytes = read_bounded(parent, name, MAX_ARTIFACT_BYTES)?;
    let text =
        std::str::from_utf8(&bytes).map_err(|_| error("unsafeOutput", "Recorder is not UTF-8"))?;
    let output = job.join("output");
    for line in text.lines() {
        let (write, name) = if let Some(value) = line.strip_prefix("INPUT ") {
            (false, value)
        } else if let Some(value) = line.strip_prefix("OUTPUT ") {
            (true, value)
        } else {
            continue;
        };
        let candidate = Path::new(name);
        let absolute = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            job.join("input").join(candidate)
        };
        let resolved = fs::canonicalize(&absolute)
            .map_err(|_| error("unsafeOutput", "Recorder refers to an unavailable file"))?;
        if if write {
            !resolved.starts_with(&output)
        } else {
            !resolved.starts_with(job) && !resolved.starts_with(runtime)
        } {
            return Err(error(
                "unsafeOutput",
                "Recorder reports a read or write outside the job/runtime profile",
            ));
        }
    }
    Ok(())
}

pub struct Worker {
    cancelled: AtomicBool,
    artifacts: Mutex<Vec<Vec<u8>>>,
}
impl Default for Worker {
    fn default() -> Self {
        Self::new()
    }
}
impl Worker {
    pub fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            artifacts: Mutex::new(Vec::new()),
        }
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
    pub fn run(&self, request: &Request, context: &TrustedContext) -> Response {
        let mut descriptors = Vec::new();
        let outcome = (|| {
            request.validate()?;
            if self.cancelled.load(Ordering::Acquire) {
                return Err(error("cancelled", "Build cancelled"));
            }
            let runtime = verify_runtime(context, request, self)?;
            #[cfg(unix)]
            supervisor::compile(self, request, context, &runtime)?;
            #[cfg(not(unix))]
            return Err(error(
                "unsupportedPlatform",
                "No supported compilation supervisor on this platform",
            ));
            let output = context.job_path.join("output");
            let stem = Path::new(&request.root)
                .file_stem()
                .and_then(|v| v.to_str())
                .ok_or_else(|| error("invalidRoot", "Invalid root name"))?;
            validate_recorder(
                &context.job_path,
                &runtime,
                &output.join(format!("{stem}.fls")),
            )?;
            if self.cancelled.load(Ordering::Acquire) {
                return Err(error("cancelled", "Build cancelled"));
            }
            let mut frozen = BTreeSet::new();
            inventory(
                &context.job_path.join("input"),
                "",
                &mut frozen,
                &mut 0,
                &mut 0,
            )?;
            if frozen != request.files.iter().map(|file| file.path.clone()).collect() {
                return Err(error(
                    "sourceModified",
                    "The compiler created or removed frozen input entries",
                ));
            }
            for file in &request.files {
                let (size, hash) = digest_file(
                    open_relative(&context.job_path.join("input"), &file.path)?,
                    file.size,
                )?;
                if size != file.size || hash != file.sha256 {
                    return Err(error(
                        "sourceModified",
                        "The compiler modified its frozen source copy",
                    ));
                }
            }
            let mut artifacts = self
                .artifacts
                .lock()
                .map_err(|_| error("internal", "Artifact lock unavailable"))?;
            artifacts.clear();
            let mut total = 0_u64;
            for (suffix, media) in [
                ("pdf", "application/pdf"),
                ("synctex.gz", "application/gzip"),
            ] {
                let name = format!("{stem}.{suffix}");
                if suffix != "pdf" && !output.join(&name).exists() {
                    continue;
                }
                let (descriptor, bytes) = read_artifact(&output, &name, media)?;
                total += descriptor.size;
                if total > MAX_ARTIFACT_BYTES {
                    return Err(error(
                        "outputLimit",
                        "Combined artifact byte budget exceeded",
                    ));
                }
                descriptors.push(descriptor);
                artifacts.push(bytes);
            }
            Ok(())
        })();
        let (logs, logs_truncated) =
            read_log(&context.job_path.join("supervisor.log")).unwrap_or_default();
        if outcome.is_err() {
            descriptors.clear();
            if let Ok(mut artifacts) = self.artifacts.lock() {
                artifacts.clear();
            }
        }
        let state = match &outcome {
            Ok(()) => "succeeded",
            Err(e) if e.code == "cancelled" => "cancelled",
            Err(_) => "failed",
        };
        Response {
            schema_version: 1,
            build_id: request.build_id.clone(),
            state,
            error: outcome.err(),
            logs,
            logs_truncated,
            artifacts: descriptors,
            containment_qualified: false,
            resource_constraints: "UNQUALIFIED: App Sandbox is the user-data/network access boundary, not a per-job container. macOS per-process RLIMIT_AS/CPU/FSIZE and sampled disk/process-tree checks do not establish hard aggregate memory/process/disk limits, prevent writes elsewhere in the service container, or prove complete escaped-descendant cleanup. Qualification on each supported OS/architecture remains release-blocking.",
        }
    }
}
