use super::*;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const WALL: Duration = Duration::from_secs(120);
const TICK: Duration = Duration::from_millis(20);
const MAX_PROCESSES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Identity {
    pid: i32,
    seconds: u64,
    micros: u64,
}
#[derive(Clone, Copy)]
struct Process {
    identity: Identity,
    parent: i32,
    group: i32,
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    #[repr(C)]
    #[derive(Default)]
    struct BsdInfo {
        flags: u32,
        status: u32,
        xstatus: u32,
        pid: u32,
        ppid: u32,
        uid: u32,
        gid: u32,
        ruid: u32,
        rgid: u32,
        svuid: u32,
        svgid: u32,
        reserved: u32,
        comm: [u8; 16],
        name: [u8; 32],
        nfiles: u32,
        pgid: u32,
        jobc: u32,
        device: u32,
        foreground: u32,
        nice: i32,
        start_seconds: u64,
        start_micros: u64,
    }
    #[link(name = "proc")]
    unsafe extern "C" {
        fn proc_listallpids(buffer: *mut libc::c_void, size: libc::c_int) -> libc::c_int;
        fn proc_pidinfo(
            pid: libc::c_int,
            flavor: libc::c_int,
            arg: u64,
            buffer: *mut libc::c_void,
            size: libc::c_int,
        ) -> libc::c_int;
    }
    pub(super) fn get(pid: i32) -> Option<Process> {
        let mut info = BsdInfo::default();
        let size = std::mem::size_of::<BsdInfo>() as i32;
        let actual = unsafe { proc_pidinfo(pid, 3, 0, (&mut info as *mut BsdInfo).cast(), size) };
        if actual != size {
            return None;
        }
        Some(Process {
            identity: Identity {
                pid,
                seconds: info.start_seconds,
                micros: info.start_micros,
            },
            parent: info.ppid as i32,
            group: info.pgid as i32,
        })
    }
    pub(super) fn all() -> Result<Vec<Process>> {
        let count = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
        if !(0..=100000).contains(&count) {
            return Err(error(
                "processInspection",
                "Unable to size the process snapshot",
            ));
        }
        let mut pids = vec![0_i32; count as usize + 4096];
        let actual = unsafe {
            proc_listallpids(
                pids.as_mut_ptr().cast(),
                (pids.len() * std::mem::size_of::<i32>()) as i32,
            )
        };
        if actual < 0 || actual as usize >= pids.len() {
            return Err(error(
                "processInspection",
                "The process snapshot was unavailable or overflowed",
            ));
        }
        pids.truncate(actual as usize);
        Ok(pids
            .into_iter()
            .filter(|pid| *pid > 0)
            .filter_map(get)
            .collect())
    }
}
#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;
    pub(super) fn get(_pid: i32) -> Option<Process> {
        None
    }
    pub(super) fn all() -> Result<Vec<Process>> {
        Err(error(
            "unsupportedPlatform",
            "The supported native supervisor requires macOS libproc",
        ))
    }
}

fn extend_known(known: &mut BTreeSet<Identity>, all: &[Process]) {
    let identities: BTreeMap<_, _> = all
        .iter()
        .map(|process| (process.identity.pid, process.identity))
        .collect();
    loop {
        let before = known.len();
        for process in all {
            if known.iter().any(|parent| {
                parent.pid == process.parent && identities.get(&parent.pid) == Some(parent)
            }) {
                known.insert(process.identity);
            }
        }
        if known.len() == before {
            break;
        }
    }
}

fn observe(known: &mut BTreeSet<Identity>, _leader: i32) -> Result<Vec<Process>> {
    let all = platform::all()?;
    extend_known(known, &all);
    Ok(all
        .into_iter()
        .filter(|process| known.contains(&process.identity))
        .collect())
}

fn cleanup(child: &mut Child, known: &mut BTreeSet<Identity>) -> Result<()> {
    let leader = child.id() as i32;
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut inspection_failed = false;
    loop {
        let processes = match observe(known, leader) {
            Ok(processes) => processes,
            Err(_) => {
                inspection_failed = true;
                known
                    .iter()
                    .filter_map(|identity| {
                        platform::get(identity.pid).filter(|process| process.identity == *identity)
                    })
                    .collect()
            }
        };
        if processes.iter().any(|process| process.group == leader) {
            unsafe {
                libc::kill(-leader, libc::SIGKILL);
            }
        }
        for process in &processes {
            if platform::get(process.identity.pid)
                .is_some_and(|current| current.identity == process.identity)
            {
                unsafe {
                    libc::kill(process.identity.pid, libc::SIGKILL);
                }
            }
        }
        let mut reaped = child.try_wait()?.is_some();
        if !reaped {
            let _ = child.kill();
            reaped = child.try_wait()?.is_some();
        }
        if reaped
            && processes.iter().all(|process| {
                platform::get(process.identity.pid)
                    .is_none_or(|current| current.identity != process.identity)
            })
        {
            return if inspection_failed {
                Err(error(
                    "cleanupIncomplete",
                    "Process inspection failed; the direct child was reaped but complete descendant cleanup is unproven",
                ))
            } else {
                Ok(())
            };
        }
        if Instant::now() >= deadline {
            return Err(error(
                "cleanupIncomplete",
                "Observed compiler descendants could not all be stopped and the child reaped within three seconds; the service must be invalidated",
            ));
        }
        thread::sleep(TICK);
    }
}

fn quota(job: &Path) -> Result<()> {
    inventory(job, "", &mut BTreeSet::new(), &mut 0, &mut 0)?;
    if fs::metadata(job.join("supervisor.log"))?.len() > MAX_LOG_BYTES as u64 {
        return Err(error("outputLimit", "Compiler log byte budget exceeded"));
    }
    Ok(())
}

fn command(
    runtime: &Path,
    context: &TrustedContext,
    tool: &str,
    arguments: &[String],
    output_directory: bool,
) -> Result<Command> {
    let job = &context.job_path;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(job.join("supervisor.log"))?;
    let mut command = if tool == "biber" {
        let mut command = Command::new(runtime.join("bin/perl"));
        command.arg(runtime.join("bin/biber"));
        command
    } else {
        Command::new(runtime.join("bin").join(tool))
    };
    command
        .args(arguments)
        .current_dir(job.join(if output_directory { "output" } else { "input" }))
        .env_clear()
        .env("PATH", runtime.join("bin"))
        .env("HOME", job.join("home"))
        .env("TMPDIR", job.join("tmp"))
        .env("TMP", job.join("tmp"))
        .env("TEMP", job.join("tmp"))
        .env("XDG_CACHE_HOME", job.join("cache"))
        .env("TEXMFHOME", job.join("home/texmf"))
        .env("TEXMFVAR", job.join("cache/texmf-var"))
        .env("TEXMFCONFIG", job.join("cache/texmf-config"))
        .env("TEXMFCACHE", job.join("output/openlatex-cache"))
        .env("VARTEXFONTS", job.join("cache/fonts"))
        .env("TEXMFCNF", runtime.join("texmf/web2c"))
        .env("TEXMFROOT", runtime)
        .env(
            "TEXMF",
            format!(
                "{{{},{}}}",
                runtime.join("texmf-dist").display(),
                runtime.join("texmf").display()
            ),
        )
        .env(
            "TEXINPUTS",
            format!(
                "{}//:{}//:{}//",
                job.join("input").display(),
                runtime.join("texmf-dist/tex").display(),
                runtime.join("texmf/tex").display()
            ),
        )
        .env(
            "BIBINPUTS",
            format!(
                "{}//:{}//",
                job.join("input").display(),
                runtime.join("texmf-dist/bibtex/bib").display()
            ),
        )
        .env(
            "BSTINPUTS",
            format!(
                "{}//:{}//",
                job.join("input").display(),
                runtime.join("texmf-dist/bibtex/bst").display()
            ),
        )
        .env("PERL5LIB", runtime.join("perl5"))
        .env("BIBER_CACHE", job.join("cache/biber"))
        .env("PAR_TEMP", job.join("cache/par"))
        .env("FONTCONFIG_FILE", runtime.join("fonts/fonts.conf"))
        .env("FONTCONFIG_PATH", runtime.join("fonts"))
        .env("OSFONTDIR", runtime.join("fonts"))
        .env("shell_escape", "f")
        .env("openin_any", "p")
        .env("openout_any", "p")
        .env("MKTEXFMT", "0")
        .env("MKTEXPK", "0")
        .env("MKTEXMF", "0")
        .env("MKTEXTFM", "0")
        .env("SOURCE_DATE_EPOCH", "0")
        .env("FORCE_SOURCE_DATE", "1")
        .env("LANG", "en_US.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            for (resource, value) in [
                (libc::RLIMIT_CPU, 60_u64),
                (libc::RLIMIT_FSIZE, 64 * 1024 * 1024),
                (libc::RLIMIT_AS, 2 * 1024 * 1024 * 1024),
                (libc::RLIMIT_CORE, 0),
                (libc::RLIMIT_NOFILE, 128),
            ] {
                let limit = libc::rlimit {
                    rlim_cur: value as libc::rlim_t,
                    rlim_max: value as libc::rlim_t,
                };
                if libc::setrlimit(resource, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            libc::umask(0o077);
            Ok(())
        });
    }
    Ok(command)
}

fn run(
    worker: &Worker,
    context: &TrustedContext,
    runtime: &Path,
    tool: &str,
    arguments: &[String],
    output_directory: bool,
    start: Instant,
) -> Result<()> {
    if worker.cancelled.load(Ordering::Acquire) {
        return Err(error("cancelled", "Build cancelled"));
    }
    platform::all()?;
    let mut child = command(runtime, context, tool, arguments, output_directory)?.spawn()?;
    let mut known = BTreeSet::new();
    if let Some(process) = platform::get(child.id() as i32) {
        known.insert(process.identity);
    }
    let result = (|| {
        if known.is_empty() {
            return Err(error(
                "processInspection",
                "The child's birth identity could not be inspected under this sandbox profile",
            ));
        }
        loop {
            if worker.cancelled.load(Ordering::Acquire) {
                return Err(error("cancelled", "Build cancelled"));
            }
            if start.elapsed() >= WALL {
                return Err(error(
                    "wallLimit",
                    "Build exceeded its 120-second wall budget",
                ));
            }
            let processes = observe(&mut known, child.id() as i32)?;
            if processes.len() > MAX_PROCESSES {
                return Err(error(
                    "processLimit",
                    "Observed compiler process budget exceeded",
                ));
            }
            quota(&context.job_path)?;
            if let Some(status) = child.try_wait()? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(error(
                        "toolFailed",
                        format!("The fixed {tool} pipeline exited with {status}"),
                    ))
                };
            }
            thread::sleep(TICK);
        }
    })();
    let cleaned = cleanup(&mut child, &mut known);
    cleaned?;
    result
}

fn signature(output: &Path) -> Result<String> {
    let mut files = BTreeSet::new();
    inventory(output, "", &mut files, &mut 0, &mut 0)?;
    let mut digest = Sha256::new();
    for name in files {
        if [
            ".aux", ".toc", ".lof", ".lot", ".out", ".bbl", ".bcf", ".idx", ".ind", ".glo", ".gls",
            ".acn", ".acr",
        ]
        .iter()
        .any(|suffix| name.ends_with(*suffix))
        {
            let (size, hash) = digest_file(open_relative(output, &name)?, MAX_ARTIFACT_BYTES)?;
            digest.update(name.as_bytes());
            digest.update(size.to_le_bytes());
            digest.update(hash.as_bytes());
        }
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn glossary_streams(text: &str) -> Result<BTreeMap<String, (String, String)>> {
    let mut streams: BTreeMap<String, (String, String)> = BTreeMap::new();
    for line in text.lines() {
        let Some(mut remaining) = line.trim().strip_prefix("\\@newglossary") else {
            continue;
        };
        let mut fields = [""; 4];
        for field in &mut fields {
            let Some(value) = remaining.strip_prefix('{') else {
                return Err(error(
                    "unsupportedProfile",
                    "Unsupported generated glossary declaration",
                ));
            };
            let Some((value, tail)) = value.split_once('}') else {
                return Err(error(
                    "unsupportedProfile",
                    "Incomplete generated glossary declaration",
                ));
            };
            *field = value;
            remaining = tail;
        }
        let reserved = [
            "pdf", "tex", "aux", "log", "fls", "xdv", "bcf", "bbl", "blg", "idx", "ind", "ilg",
            "ist", "synctex", "gz", "toc", "out", "lof", "lot",
        ];
        if (!remaining.trim().is_empty() && !remaining.trim().starts_with('%'))
            || fields[0].is_empty()
            || fields[0].len() > 128
            || fields[1..].iter().any(|extension| {
                extension.is_empty()
                    || extension.len() > 16
                    || !extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
                    || reserved.contains(extension)
            })
            || fields[1] == fields[2]
            || fields[1] == fields[3]
            || fields[2] == fields[3]
        {
            return Err(error(
                "unsupportedProfile",
                "Glossary extensions must be distinct non-reserved alphanumeric extensions in the fixed makeindex profile",
            ));
        }
        if let Some(previous) = streams.get(fields[3]) {
            if previous.0 != fields[2] || previous.1 != fields[1] {
                return Err(error(
                    "unsupportedProfile",
                    "Conflicting generated glossary stream declarations",
                ));
            }
        } else {
            streams.insert(
                fields[3].to_owned(),
                (fields[2].to_owned(), fields[1].to_owned()),
            );
        }
    }
    Ok(streams)
}

fn auxiliary(
    worker: &Worker,
    context: &TrustedContext,
    runtime: &Path,
    stem: &str,
    seen: &mut BTreeMap<String, String>,
    start: Instant,
) -> Result<bool> {
    let output = context.job_path.join("output");
    let mut files = BTreeSet::new();
    inventory(&output, "", &mut files, &mut 0, &mut 0)?;
    for name in &files {
        validate_relative(name)?;
    }
    let mut changed = false;
    let mut glossaries = BTreeMap::from([
        ("glo".to_owned(), ("gls".to_owned(), "glg".to_owned())),
        ("acn".to_owned(), ("acr".to_owned(), "alg".to_owned())),
    ]);
    for name in files.iter().filter(|name| name.ends_with(".aux")) {
        let bytes = read_bounded(&output, name, MAX_ARTIFACT_BYTES)?;
        let text = String::from_utf8_lossy(&bytes);
        glossaries.extend(glossary_streams(&text)?);
    }
    let bcf = format!("{stem}.bcf");
    if files.contains(&bcf) {
        let (_, hash) = digest_file(open_relative(&output, &bcf)?, MAX_ARTIFACT_BYTES)?;
        if seen.get(&bcf) != Some(&hash) {
            run(
                worker,
                context,
                runtime,
                "biber",
                &[
                    "--noconf".into(),
                    "--input-directory".into(),
                    output.to_string_lossy().into_owned(),
                    "--output-directory".into(),
                    output.to_string_lossy().into_owned(),
                    stem.into(),
                ],
                false,
                start,
            )?;
            seen.insert(bcf, hash);
            changed = true;
        }
    } else {
        for name in files.iter().filter(|name| name.ends_with(".aux")) {
            let bytes = read_bounded(&output, name, MAX_ARTIFACT_BYTES)?;
            if !bytes.windows(8).any(|bytes| bytes == b"\\bibdata") {
                continue;
            }
            let hash = hex_digest(&bytes);
            if seen.get(name) != Some(&hash) {
                let base = name
                    .strip_suffix(".aux")
                    .ok_or_else(|| error("unsafeOutput", "Invalid bibliography input"))?;
                run(
                    worker,
                    context,
                    runtime,
                    "bibtex",
                    &[base.into()],
                    true,
                    start,
                )?;
                seen.insert(name.clone(), hash);
                changed = true;
            }
        }
    }
    for name in files.iter().filter(|name| {
        name.ends_with(".idx")
            || name
                .rsplit_once('.')
                .is_some_and(|(_, extension)| glossaries.contains_key(extension))
    }) {
        let (_, hash) = digest_file(open_relative(&output, name)?, MAX_ARTIFACT_BYTES)?;
        if seen.get(name) == Some(&hash) {
            continue;
        }
        let mut args = Vec::new();
        if !name.ends_with(".idx") {
            let style = format!("{stem}.ist");
            if !files.contains(&style) {
                return Err(error(
                    "unsupportedProfile",
                    "Glossary generation requires the generated makeindex style in the fixed profile",
                ));
            }
            let base = name
                .rsplit_once('.')
                .ok_or_else(|| error("unsafeOutput", "Invalid glossary input"))?
                .0;
            let extension = name
                .rsplit_once('.')
                .ok_or_else(|| error("unsafeOutput", "Invalid glossary stream"))?
                .1;
            let (extension, log) = glossaries
                .get(extension)
                .ok_or_else(|| error("unsupportedProfile", "Unknown glossary stream"))?;
            args.extend([
                "-s".into(),
                style,
                "-o".into(),
                format!("{base}.{extension}"),
                "-t".into(),
                format!("{base}.{log}"),
            ]);
        }
        args.push(name.clone());
        run(worker, context, runtime, "makeindex", &args, true, start)?;
        seen.insert(name.clone(), hash);
        changed = true;
    }
    Ok(changed)
}

pub(super) fn compile(
    worker: &Worker,
    request: &Request,
    context: &TrustedContext,
    runtime: &Path,
) -> Result<()> {
    let job = fs::canonicalize(&context.job_path)?;
    if job != context.job_path {
        return Err(error("unsafeJob", "The private job path must be canonical"));
    }
    let start = Instant::now();
    let stem = Path::new(&request.root)
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| error("invalidRoot", "Root filename is unavailable"))?;
    let mut args: Vec<String> = [
        "-no-shell-escape",
        "-interaction=nonstopmode",
        "-halt-on-error",
        "-file-line-error",
        "-recorder",
        "-synctex=1",
    ]
    .iter()
    .map(|s| (*s).into())
    .collect();
    if matches!(request.engine, Engine::Lualatex) {
        args.extend(["--safer".into(), "--nosocket".into()]);
    }
    if matches!(request.engine, Engine::Xelatex) {
        args.push("-no-pdf".into());
    }
    args.push(format!(
        "-output-directory={}",
        job.join("output").display()
    ));
    args.push(format!("-jobname={stem}"));
    args.push(format!("\"./{}\"", request.root));
    let mut previous = None;
    let mut seen = BTreeMap::new();
    for _pass in 0..8 {
        run(
            worker,
            context,
            runtime,
            request.engine.tool(),
            &args,
            false,
            start,
        )?;
        if matches!(request.engine, Engine::Xelatex) {
            run(
                worker,
                context,
                runtime,
                "xdvipdfmx",
                &["-o".into(), format!("{stem}.pdf"), format!("{stem}.xdv")],
                true,
                start,
            )?;
        }
        let auxiliary_changed = auxiliary(worker, context, runtime, stem, &mut seen, start)?;
        let current = signature(&job.join("output"))?;
        if previous.as_ref() == Some(&current) && !auxiliary_changed {
            let log = read_bounded(
                &job.join("output"),
                &format!("{stem}.log"),
                MAX_ARTIFACT_BYTES,
            )?;
            let text = String::from_utf8_lossy(&log).to_lowercase();
            if [
                "undefined references",
                "undefined citations",
                "rerun to get",
                "please (re)run biber",
                "please rerun latex",
            ]
            .iter()
            .any(|message| text.contains(*message))
            {
                return Err(error(
                    "unresolvedReferences",
                    "The fixed multi-pass pipeline left unresolved references or bibliography work",
                ));
            }
            return Ok(());
        }
        previous = Some(current);
    }
    Err(error(
        "passLimit",
        "The fixed multi-pass pipeline did not converge within eight passes",
    ))
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    fn process(pid: i32, parent: i32, seconds: u64) -> Process {
        Process {
            identity: Identity {
                pid,
                seconds,
                micros: 0,
            },
            parent,
            group: pid,
        }
    }

    #[test]
    fn reused_parent_pid_does_not_capture_an_unrelated_process_tree() {
        let original = process(100, 1, 10);
        let reused = process(100, 1, 20);
        let unrelated = process(101, 100, 21);
        let mut known = BTreeSet::from([original.identity]);
        extend_known(&mut known, &[reused, unrelated]);
        assert!(!known.contains(&reused.identity));
        assert!(!known.contains(&unrelated.identity));
    }

    #[test]
    fn discovers_nested_descendants_but_preserves_reparented_birth_identity() {
        let root = process(100, 1, 10);
        let child = process(101, 100, 11);
        let grandchild = process(102, 101, 12);
        let mut known = BTreeSet::from([root.identity]);
        extend_known(&mut known, &[grandchild, child, root]);
        assert!(known.contains(&grandchild.identity));
        let reparented = Process {
            parent: 1,
            ..grandchild
        };
        extend_known(&mut known, &[reparented]);
        assert!(known.contains(&reparented.identity));
        assert!(!known.contains(&process(102, 1, 99).identity));
    }
}

#[cfg(test)]
mod glossary_tests {
    use super::*;

    #[test]
    fn custom_glossary_streams_keep_their_declared_output_extensions() {
        let value = glossary_streams(
            "\\@newglossary{symbols}{slg}{sls}{slo}\n\\@newglossary{main}{glg}{gls}{glo}\n",
        )
        .unwrap();
        assert_eq!(value.get("slo"), Some(&("sls".into(), "slg".into())));
        assert_eq!(value.get("glo"), Some(&("gls".into(), "glg".into())));
    }

    #[test]
    fn glossary_extensions_cannot_become_paths_or_tool_options() {
        for text in [
            "\\@newglossary{x}{glg}{../escape}{glo}",
            "\\@newglossary{x}{glg}{gls}{-s}",
            "\\@newglossary{x}{glg}{gls}{glo}trailing",
            "\\@newglossary{x}{glg}{pdf}{glo}",
        ] {
            assert_eq!(
                glossary_streams(text).unwrap_err().code,
                "unsupportedProfile"
            );
        }
    }
}
