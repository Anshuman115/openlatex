use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek},
    path::Path,
};

pub(super) fn hash_file(file: &mut File) -> io::Result<String> {
    let initial = file.metadata()?;
    if !initial.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "History content is not a regular file.",
        ));
    }
    file.rewind()?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let observed = file.metadata()?;
        if initial.len() != observed.len()
            || initial.mtime() != observed.mtime()
            || initial.mtime_nsec() != observed.mtime_nsec()
            || initial.ctime() != observed.ctime()
            || initial.ctime_nsec() != observed.ctime_nsec()
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "File content or metadata changed while hashing; retry after the external save completes.",
            ));
        }
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(unix)]
pub(super) use unix::{create_directory, open_entry, publish_file, remove_directory, remove_file};

#[cfg(unix)]
mod unix {
    use super::*;
    use std::{
        ffi::{CStr, CString},
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::fs::{MetadataExt, PermissionsExt},
        },
        path::Component,
    };

    fn invalid(message: impl Into<String>) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, message.into())
    }

    fn conflict(path: &Path, temporary: &CStr, detail: impl std::fmt::Display) -> io::Error {
        let recovery = path.with_file_name(std::ffi::OsStr::from_bytes(temporary.to_bytes()));
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "Restore conflicts at {}; {detail}. Inspect {} and {} before retrying; recoverable content has been retained.",
                path.display(),
                path.display(),
                recovery.display()
            ),
        )
    }

    use std::os::unix::ffi::OsStrExt;

    fn validate(path: &Path) -> io::Result<()> {
        if path.as_os_str().is_empty()
            || path
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            || path
                .as_os_str()
                .as_bytes()
                .split(|byte| *byte == b'/')
                .any(|part| part == b"." || part == b".." || part.is_empty())
        {
            return Err(invalid(
                "History filesystem paths must contain only normal relative components.",
            ));
        }
        Ok(())
    }

    fn c_name(name: &std::ffi::OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes())
            .map_err(|_| invalid("History filesystem path contains a NUL byte."))
    }

    fn parent_directory(root: &File, path: &Path) -> io::Result<(File, CString)> {
        validate(path)?;
        let mut components = path.components().peekable();
        let mut parent = root.try_clone()?;
        if !parent.metadata()?.is_dir() {
            return Err(invalid("History root is not a directory."));
        }
        while let Some(component) = components.next() {
            let name = c_name(component.as_os_str())?;
            if components.peek().is_none() {
                return Ok((parent, name));
            }
            parent = open_at(&parent, &name, libc::O_RDONLY | libc::O_DIRECTORY)?;
        }
        Err(invalid("History filesystem path has no filename."))
    }

    fn open_at(parent: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if fd == -1 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        let kind = file.metadata()?.file_type();
        if !kind.is_file() && !kind.is_dir() {
            return Err(invalid(
                "History filesystem entry is neither a regular file nor a directory.",
            ));
        }
        Ok(file)
    }

    pub(crate) fn open_entry(root: &File, path: &Path) -> io::Result<File> {
        let (parent, name) = parent_directory(root, path)?;
        open_at(&parent, &name, libc::O_RDONLY)
    }

    fn optional_file(parent: &File, name: &CStr) -> io::Result<Option<File>> {
        match open_at(parent, name, libc::O_RDONLY) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn temporary_name(temporary: &str, name: &CStr) -> io::Result<CString> {
        let path = Path::new(temporary);
        validate(path)?;
        if path.components().count() != 1 {
            return Err(invalid(
                "Restore temporary name must be a single component.",
            ));
        }
        let temporary = c_name(path.as_os_str())?;
        if temporary.as_c_str() == name {
            return Err(invalid("Restore temporary name aliases its source."));
        }
        Ok(temporary)
    }

    fn mode(file: &File, desired: u32) -> io::Result<()> {
        if desired & !0o777 != 0 {
            return Err(invalid(
                "Snapshot permissions exceed POSIX permission bits.",
            ));
        }
        file.set_permissions(std::fs::Permissions::from_mode(desired))
    }

    fn same_entry(parent: &File, name: &CStr, file: &File) -> io::Result<bool> {
        let Some(current) = optional_file(parent, name)? else {
            return Ok(false);
        };
        let expected = file.metadata()?;
        let observed = current.metadata()?;
        Ok(expected.dev() == observed.dev() && expected.ino() == observed.ino())
    }

    fn cleanup_known(
        parent: &File,
        temporary: &CStr,
        before: Option<&str>,
        after: &str,
        path: &Path,
    ) -> io::Result<()> {
        let Some(mut file) = optional_file(parent, temporary)? else {
            return Ok(());
        };
        let observed = hash_file(&mut file).map_err(|error| conflict(path, temporary, error))?;
        if observed != after && Some(observed.as_str()) != before {
            return Err(conflict(
                path,
                temporary,
                "the recovery temporary contains an external version",
            ));
        }
        if !same_entry(parent, temporary, &file)? {
            return Err(conflict(
                path,
                temporary,
                "the recovery temporary changed during cleanup",
            ));
        }
        let result = unsafe { libc::unlinkat(parent.as_raw_fd(), temporary.as_ptr(), 0) };
        if result == -1 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::NotFound {
                return Err(error);
            }
        }
        parent.sync_all()
    }

    #[cfg(target_os = "macos")]
    fn atomic_rename(parent: &File, from: &CStr, to: &CStr, exchange: bool) -> io::Result<()> {
        let flags = if exchange {
            libc::RENAME_SWAP
        } else {
            libc::RENAME_EXCL
        };
        let result = unsafe {
            libc::renameatx_np(
                parent.as_raw_fd(),
                from.as_ptr(),
                parent.as_raw_fd(),
                to.as_ptr(),
                flags,
            )
        };
        rename_result(result)
    }

    #[cfg(target_os = "linux")]
    fn atomic_rename(parent: &File, from: &CStr, to: &CStr, exchange: bool) -> io::Result<()> {
        let flags = if exchange {
            libc::RENAME_EXCHANGE
        } else {
            libc::RENAME_NOREPLACE
        };
        let result = unsafe {
            libc::renameat2(
                parent.as_raw_fd(),
                from.as_ptr(),
                parent.as_raw_fd(),
                to.as_ptr(),
                flags,
            )
        };
        rename_result(result)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn atomic_rename(_parent: &File, _from: &CStr, _to: &CStr, _exchange: bool) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Restore requires atomic exchange and no-replace rename support; this Unix platform is not qualified.",
        ))
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn rename_result(result: libc::c_int) -> io::Result<()> {
        if result != -1 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if matches!(
            error.raw_os_error(),
            Some(libc::ENOSYS | libc::EINVAL | libc::ENOTSUP)
        ) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "The project filesystem does not support the atomic exchange/no-replace rename required for safe restore: {error}"
                ),
            ));
        }
        Err(error)
    }

    #[cfg(target_os = "macos")]
    fn inherit_metadata(source: &File, destination: &File) -> io::Result<()> {
        let result = unsafe {
            libc::fcopyfile(
                source.as_raw_fd(),
                destination.as_raw_fd(),
                std::ptr::null_mut(),
                libc::COPYFILE_ACL | libc::COPYFILE_XATTR,
            )
        };
        if result == -1 {
            return Err(io::Error::other(format!(
                "Cannot preserve incumbent ACLs and extended attributes: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn inherit_metadata(source: &File, destination: &File) -> io::Result<()> {
        let length = unsafe { libc::flistxattr(source.as_raw_fd(), std::ptr::null_mut(), 0) };
        if length == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ENOTSUP) {
                return Ok(());
            }
            return Err(error);
        }
        let mut names = vec![0_u8; length as usize];
        let count =
            unsafe { libc::flistxattr(source.as_raw_fd(), names.as_mut_ptr().cast(), names.len()) };
        if count == -1 {
            return Err(io::Error::last_os_error());
        }
        let destination_length =
            unsafe { libc::flistxattr(destination.as_raw_fd(), std::ptr::null_mut(), 0) };
        if destination_length == -1 {
            return Err(io::Error::last_os_error());
        }
        let mut destination_names = vec![0_u8; destination_length as usize];
        let destination_count = unsafe {
            libc::flistxattr(
                destination.as_raw_fd(),
                destination_names.as_mut_ptr().cast(),
                destination_names.len(),
            )
        };
        if destination_count == -1 {
            return Err(io::Error::last_os_error());
        }
        for name in destination_names[..destination_count as usize]
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
        {
            let name =
                CString::new(name).map_err(|_| invalid("Invalid extended attribute name."))?;
            let result = unsafe { libc::fremovexattr(destination.as_raw_fd(), name.as_ptr()) };
            if result == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        for name in names[..count as usize]
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
        {
            let name =
                CString::new(name).map_err(|_| invalid("Invalid extended attribute name."))?;
            let length = unsafe {
                libc::fgetxattr(source.as_raw_fd(), name.as_ptr(), std::ptr::null_mut(), 0)
            };
            if length == -1 {
                return Err(io::Error::last_os_error());
            }
            let mut value = vec![0_u8; length as usize];
            let count = unsafe {
                libc::fgetxattr(
                    source.as_raw_fd(),
                    name.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                )
            };
            if count == -1 {
                return Err(io::Error::last_os_error());
            }
            let result = unsafe {
                libc::fsetxattr(
                    destination.as_raw_fd(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    count as usize,
                    0,
                )
            };
            if result == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn inherit_metadata(_source: &File, _destination: &File) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Incumbent filesystem metadata preservation is not qualified on this platform.",
        ))
    }

    fn rollback_publication(
        parent: &File,
        name: &CStr,
        temporary: &CStr,
        path: &Path,
    ) -> io::Error {
        #[cfg(test)]
        if let Err(error) = super::super::fault_tests::boundary("restore.before-rollback") {
            return error;
        }
        let rollback = match atomic_rename(parent, temporary, name, true) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                atomic_rename(parent, temporary, name, false)
            }
            result => result,
        };
        match rollback.and_then(|()| parent.sync_all()) {
            Ok(()) => conflict(
                path,
                temporary,
                "the displaced external version was restored; any version displaced during rollback remains at the recovery temporary",
            ),
            Err(error) => conflict(
                path,
                temporary,
                format!(
                    "automatic rollback could not complete ({error}); both names must be inspected"
                ),
            ),
        }
    }

    pub(crate) fn publish_file(
        root: &File,
        path: &Path,
        input: &mut File,
        temporary: &str,
        before: Option<&str>,
        after: &str,
        desired_mode: u32,
    ) -> io::Result<()> {
        if desired_mode & !0o777 != 0 {
            return Err(invalid(
                "Snapshot permissions exceed POSIX permission bits.",
            ));
        }
        let (parent, name) = parent_directory(root, path)?;
        let temporary = temporary_name(temporary, &name)?;
        let mut recovery = optional_file(&parent, &temporary)?;
        let recovery_hash = recovery
            .as_mut()
            .map(hash_file)
            .transpose()
            .map_err(|error| conflict(path, &temporary, error))?;
        if recovery_hash
            .as_deref()
            .is_some_and(|hash| hash != after && Some(hash) != before)
        {
            return Err(conflict(
                path,
                &temporary,
                "the recovery temporary contains an external version",
            ));
        }
        let mut incumbent = optional_file(&parent, &name)?;
        let current = incumbent
            .as_mut()
            .map(hash_file)
            .transpose()
            .map_err(|error| conflict(path, &temporary, error))?;
        if current.as_deref() == Some(after) {
            let file = incumbent
                .as_ref()
                .ok_or_else(|| invalid("Missing restored file."))?;
            mode(file, desired_mode)?;
            file.sync_all()?;
            return cleanup_known(&parent, &temporary, before, after, path);
        }
        if current.as_deref() != before {
            return Err(conflict(
                path,
                &temporary,
                "the working file no longer matches the restore baseline",
            ));
        }
        let mut staged = if recovery_hash.as_deref() == Some(after) {
            let recovered = recovery
                .take()
                .ok_or_else(|| invalid("Missing restore temporary."))?;
            mode(&recovered, 0o600)?;
            let file = open_at(&parent, &temporary, libc::O_RDWR)?;
            let old = recovered.metadata()?;
            let new = file.metadata()?;
            if old.dev() != new.dev() || old.ino() != new.ino() {
                return Err(conflict(
                    path,
                    &temporary,
                    "the reusable restore temporary was replaced",
                ));
            }
            file
        } else {
            cleanup_known(&parent, &temporary, before, after, path)?;
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    temporary.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if fd == -1 {
                let error = io::Error::last_os_error();
                return Err(if error.kind() == io::ErrorKind::AlreadyExists {
                    conflict(
                        path,
                        &temporary,
                        "the recovery temporary appeared during staging",
                    )
                } else {
                    error
                });
            }
            let mut file = unsafe { File::from_raw_fd(fd) };
            input.rewind()?;
            io::copy(input, &mut file)?;
            if hash_file(&mut file)? != after {
                return Err(conflict(
                    path,
                    &temporary,
                    "staged bytes do not match the desired history object",
                ));
            }
            file
        };
        if let Some(file) = &incumbent {
            inherit_metadata(file, &staged)?;
        }
        mode(&staged, desired_mode)?;
        staged.sync_all()?;
        parent.sync_all()?;
        #[cfg(test)]
        super::super::fault_tests::boundary("restore.file-synced")?;
        if hash_file(&mut staged)? != after || !same_entry(&parent, &temporary, &staged)? {
            return Err(conflict(
                path,
                &temporary,
                "the staged file changed before atomic publication",
            ));
        }
        let exchange = before.is_some();
        if let Err(error) = atomic_rename(&parent, &temporary, &name, exchange) {
            return Err(
                if matches!(
                    error.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
                ) {
                    conflict(
                        path,
                        &temporary,
                        format!("atomic publication could not claim its destination ({error})"),
                    )
                } else {
                    error
                },
            );
        }
        parent.sync_all()?;
        #[cfg(test)]
        super::super::fault_tests::boundary("restore.file-swapped")?;
        if !exchange {
            let mut published = open_at(&parent, &name, libc::O_RDONLY)?;
            if hash_file(&mut published)? != after {
                return Err(conflict(
                    path,
                    &temporary,
                    "the published file changed concurrently",
                ));
            }
            return Ok(());
        }
        let displaced = optional_file(&parent, &temporary);
        let mut displaced = match displaced {
            Ok(Some(file)) => file,
            Ok(None) => {
                return Err(conflict(
                    path,
                    &temporary,
                    "the displaced recovery entry disappeared",
                ));
            }
            Err(_) => return Err(rollback_publication(&parent, &name, &temporary, path)),
        };
        let displaced_hash = match hash_file(&mut displaced) {
            Ok(hash) => hash,
            Err(_) => return Err(rollback_publication(&parent, &name, &temporary, path)),
        };
        if Some(displaced_hash.as_str()) != before && displaced_hash != after {
            return Err(rollback_publication(&parent, &name, &temporary, path));
        }
        let mut published = optional_file(&parent, &name)?.ok_or_else(|| {
            conflict(
                path,
                &temporary,
                "the published file disappeared concurrently",
            )
        })?;
        if hash_file(&mut published).map_err(|error| conflict(path, &temporary, error))? != after
            || !same_entry(&parent, &name, &staged)?
        {
            return Err(conflict(
                path,
                &temporary,
                "the published file changed concurrently; its predecessor remains at the recovery temporary",
            ));
        }
        if let Err(error) = mode(&staged, 0o600)
            .and_then(|()| inherit_metadata(&displaced, &staged))
            .and_then(|()| mode(&staged, desired_mode))
            .and_then(|()| staged.sync_all())
        {
            let rollback = rollback_publication(&parent, &name, &temporary, path);
            return Err(conflict(
                path,
                &temporary,
                format!("cannot preserve incumbent metadata ({error}); {rollback}"),
            ));
        }
        cleanup_known(&parent, &temporary, before, after, path)
    }

    pub(crate) fn remove_file(
        root: &File,
        path: &Path,
        temporary: &str,
        before: &str,
    ) -> io::Result<()> {
        let (parent, name) = match parent_directory(root, path) {
            Ok(parent) => parent,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let temporary = temporary_name(temporary, &name)?;
        if let Some(mut recovery) = optional_file(&parent, &temporary)? {
            if hash_file(&mut recovery).map_err(|error| conflict(path, &temporary, error))?
                != before
            {
                return Err(conflict(
                    path,
                    &temporary,
                    "the deletion quarantine contains an external version",
                ));
            }
            if optional_file(&parent, &name)?.is_none() {
                return cleanup_known(&parent, &temporary, Some(before), before, path);
            }
            return Err(conflict(
                path,
                &temporary,
                "both the source and an interrupted deletion quarantine exist",
            ));
        }
        #[cfg(test)]
        super::super::fault_tests::boundary("restore.before-quarantine")?;
        if let Err(error) = atomic_rename(&parent, &name, &temporary, false) {
            return match error.kind() {
                io::ErrorKind::NotFound => Ok(()),
                io::ErrorKind::AlreadyExists => Err(conflict(
                    path,
                    &temporary,
                    "the deletion quarantine appeared concurrently",
                )),
                _ => Err(error),
            };
        }
        parent.sync_all()?;
        #[cfg(test)]
        super::super::fault_tests::boundary("restore.file-quarantined")?;
        let observed = optional_file(&parent, &temporary).and_then(|file| {
            let mut file = file.ok_or_else(|| invalid("Deletion quarantine disappeared."))?;
            hash_file(&mut file)
        });
        if observed.as_deref().ok() != Some(before) {
            let rollback =
                atomic_rename(&parent, &temporary, &name, false).and_then(|()| parent.sync_all());
            return Err(match rollback {
                Ok(()) => conflict(
                    path,
                    &temporary,
                    "the quarantined external version was restored to its original path",
                ),
                Err(error) => conflict(
                    path,
                    &temporary,
                    format!(
                        "deletion rollback could not complete ({error}); the quarantine and current source are retained"
                    ),
                ),
            });
        }
        if optional_file(&parent, &name)?.is_some() {
            return Err(conflict(
                path,
                &temporary,
                "a new source appeared during deletion; it and the quarantine are retained",
            ));
        }
        cleanup_known(&parent, &temporary, Some(before), before, path)
    }

    pub(crate) fn create_directory(root: &File, path: &Path, desired_mode: u32) -> io::Result<()> {
        if desired_mode & !0o777 != 0 {
            return Err(invalid(
                "Snapshot permissions exceed POSIX permission bits.",
            ));
        }
        let (parent, name) = parent_directory(root, path)?;
        let result = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) };
        if result == -1 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        let directory = open_at(&parent, &name, libc::O_RDONLY | libc::O_DIRECTORY)?;
        mode(&directory, desired_mode)?;
        directory.sync_all()?;
        parent.sync_all()
    }

    pub(crate) fn remove_directory(root: &File, path: &Path) -> io::Result<()> {
        let (parent, name) = match parent_directory(root, path) {
            Ok(parent) => parent,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let result =
            unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
        if result == -1 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::NotFound {
                return Ok(());
            }
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOTEMPTY | libc::EEXIST | libc::ENOTDIR)
            ) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "Restore cannot remove directory {}: it is nonempty or its type changed; unknown entries are preserved.",
                        path.display()
                    ),
                ));
            }
            return Err(error);
        }
        parent.sync_all()
    }
}

#[cfg(not(unix))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "Safe dirfd-relative history restore is not qualified on this platform.",
    )
}

#[cfg(not(unix))]
pub(super) fn open_entry(_root: &File, _path: &Path) -> io::Result<File> {
    Err(unsupported())
}
#[cfg(not(unix))]
pub(super) fn publish_file(
    _root: &File,
    _path: &Path,
    _input: &mut File,
    _temporary: &str,
    _before: Option<&str>,
    _after: &str,
    _mode: u32,
) -> io::Result<()> {
    Err(unsupported())
}
#[cfg(not(unix))]
pub(super) fn remove_file(
    _root: &File,
    _path: &Path,
    _temporary: &str,
    _before: &str,
) -> io::Result<()> {
    Err(unsupported())
}
#[cfg(not(unix))]
pub(super) fn create_directory(_root: &File, _path: &Path, _mode: u32) -> io::Result<()> {
    Err(unsupported())
}
#[cfg(not(unix))]
pub(super) fn remove_directory(_root: &File, _path: &Path) -> io::Result<()> {
    Err(unsupported())
}
