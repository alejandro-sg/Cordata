//! `edit_file`'s write, one folder at a time beneath a resolved root (C2, L5 of the 2026-12-07 audit). The path was
//! judged on where it lands; this makes the write land there too. Every folder below the root is opened with
//! `O_NOFOLLOW` (and made with `mkdirat` when missing), and the file itself is opened with `O_NOFOLLOW`, so a symlink
//! swapped in after the check fails the edit instead of carrying it out of the project. A file with other hard links
//! is refused: writing it would change the file outside the project that shares it.

use std::ffi::CString;
use std::io::Write as _;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path};

fn cstring(bytes: &[u8]) -> std::io::Result<CString> {
    CString::new(bytes).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "a path with a NUL byte"))
}

fn owned(fd: libc::c_int) -> std::io::Result<OwnedFd> {
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        // SAFETY: `fd` was just returned by `open`/`openat` and is owned by nothing else.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn open_dir_at(dir: &OwnedFd, name: &CString) -> std::io::Result<OwnedFd> {
    // SAFETY: `dir` is an open folder and `name` a NUL-terminated string; the result is checked by `owned`.
    owned(unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) })
}

/// Writes `contents` to `rel` beneath `root` (a resolved folder), creating missing folders, never following a link.
pub(crate) fn write(root: &Path, rel: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut names = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(name) => names.push(cstring(name.as_bytes())?),
            Component::CurDir => {}
            _ => return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a plain path beneath the project")),
        }
    }
    let Some((leaf, folders)) = names.split_last() else {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "no file name"));
    };
    let root_c = cstring(root.as_os_str().as_bytes())?;
    // SAFETY: a NUL-terminated path; the result is checked by `owned`.
    let mut dir = owned(unsafe { libc::open(root_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) })?;
    for name in folders {
        dir = match open_dir_at(&dir, name) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // SAFETY: as above; a folder that appeared meanwhile is opened below like any other.
                if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o777) } != 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(error);
                    }
                }
                open_dir_at(&dir, name)?
            }
            other => other?,
        };
    }
    // `O_NONBLOCK`: a FIFO planted at the name must not hang the open; a regular file ignores it.
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: as above; the mode is the usual 0666 before the umask, as `std::fs::write` creates files.
    let file = std::fs::File::from(owned(unsafe { libc::openat(dir.as_raw_fd(), leaf.as_ptr(), flags, 0o666 as libc::c_uint) })?);
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    if meta.nlink() > 1 {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "the file has other hard links, which may lie outside the project"));
    }
    file.set_len(0)?;
    (&file).write_all(contents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_beneath_the_root_and_refuses_links() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (root, outside) = (base.join("p"), base.join("o"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        write(&root, Path::new("new/dir/a.txt"), b"hi").unwrap();
        assert_eq!(std::fs::read_to_string(root.join("new/dir/a.txt")).unwrap(), "hi");
        write(&root, Path::new("new/dir/a.txt"), b"x").unwrap();
        assert_eq!(std::fs::read_to_string(root.join("new/dir/a.txt")).unwrap(), "x", "truncated, then written");
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        assert!(write(&root, Path::new("link/evil"), b"x").is_err(), "a folder that is a link");
        std::os::unix::fs::symlink(outside.join("leaf"), root.join("leaf")).unwrap();
        assert!(write(&root, Path::new("leaf"), b"x").is_err(), "a file name that is a link");
        std::fs::write(outside.join("shared"), "orig").unwrap();
        std::fs::hard_link(outside.join("shared"), root.join("shared")).unwrap();
        assert!(write(&root, Path::new("shared"), b"x").is_err(), "a hard link to a file outside");
        assert!(!outside.join("evil").exists() && !outside.join("leaf").exists());
        assert_eq!(std::fs::read_to_string(outside.join("shared")).unwrap(), "orig");
        assert!(write(&root, Path::new("../escape"), b"x").is_err());
    }
}
