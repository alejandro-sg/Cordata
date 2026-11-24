//! File changes inside one folder that never follow a symlink: every step opens the next folder relative to the last
//! with `O_NOFOLLOW` (`openat`), so a folder swapped for a link between a check and a write cannot redirect the write.
//! Files are written to a temporary name and renamed into place.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;

pub(crate) struct Root {
    fd: OwnedFd,
}

fn name(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a path holds a NUL byte"))
}

fn check(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 { Err(io::Error::last_os_error()) } else { Ok(ret) }
}

fn open_at(dir: RawFd, component: &str, flags: libc::c_int, mode: libc::c_uint) -> io::Result<OwnedFd> {
    let c = name(component)?;
    // SAFETY: `c` is a valid C string for the call; a returned fd is owned by nobody else.
    let fd = check(unsafe { libc::openat(dir, c.as_ptr(), flags | libc::O_CLOEXEC | libc::O_NOFOLLOW, mode) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn errno(e: &io::Error) -> i32 {
    e.raw_os_error().unwrap_or(0)
}

fn not_plain(path: &str) -> io::Error {
    io::Error::other(format!("{path} is not a plain folder or file (a symlink?)"))
}

impl Root {
    pub(crate) fn open(dest: &Path) -> io::Result<Self> {
        let file = File::open(dest)?;
        if !file.metadata()?.is_dir() {
            return Err(io::Error::other(format!("{} is not a folder", dest.display())));
        }
        Ok(Self { fd: file.into() })
    }

    /// The folder holding `path`'s last component, and that component. `None` when a folder on the way is missing
    /// and `created` is `None`; with `created`, missing folders are made and their relative paths pushed.
    fn parent<'p>(&self, path: &'p str, mut created: Option<&mut Vec<String>>) -> io::Result<Option<(OwnedFd, &'p str)>> {
        let parts: Vec<&str> = path.split('/').collect();
        let (last, folders) = parts.split_last().expect("split yields one part");
        let mut current = self.fd.try_clone()?;
        for (i, folder) in folders.iter().enumerate() {
            let flags = libc::O_RDONLY | libc::O_DIRECTORY;
            current = match open_at(current.as_raw_fd(), folder, flags, 0) {
                Ok(fd) => fd,
                Err(e) if errno(&e) == libc::ENOENT => {
                    let Some(made) = created.as_deref_mut() else { return Ok(None) };
                    let c = name(folder)?;
                    // SAFETY: valid C string and an open folder fd.
                    match check(unsafe { libc::mkdirat(current.as_raw_fd(), c.as_ptr(), 0o755) }) {
                        Ok(_) => made.push(folders[..=i].join("/")),
                        Err(e) if errno(&e) == libc::EEXIST => {}
                        Err(e) => return Err(e),
                    }
                    open_at(current.as_raw_fd(), folder, flags, 0)?
                }
                Err(e) if matches!(errno(&e), libc::ELOOP | libc::ENOTDIR) => return Err(not_plain(path)),
                Err(e) => return Err(e),
            };
        }
        Ok(Some((current, last)))
    }

    /// A regular file's bytes, `None` when it is missing.
    pub(crate) fn read(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
        let Some((dir, last)) = self.parent(path, None)? else { return Ok(None) };
        let fd = match open_at(dir.as_raw_fd(), last, libc::O_RDONLY, 0) {
            Ok(fd) => fd,
            Err(e) if errno(&e) == libc::ENOENT => return Ok(None),
            Err(e) if errno(&e) == libc::ELOOP => return Err(not_plain(path)),
            Err(e) => return Err(e),
        };
        let mut file = File::from(fd);
        if !file.metadata()?.is_file() {
            return Err(not_plain(path));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    }

    pub(crate) fn write(&self, path: &str, bytes: &[u8], created: &mut Vec<String>) -> io::Result<()> {
        let (dir, last) = self.parent(path, Some(created))?.expect("folders are created");
        let temp = format!(".{last}.learn-tmp");
        let (t, l) = (name(&temp)?, name(last)?);
        // SAFETY: valid C strings and an open folder fd, here and below.
        unsafe { libc::unlinkat(dir.as_raw_fd(), t.as_ptr(), 0) };
        let mut file = File::from(open_at(dir.as_raw_fd(), &temp, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o644)?);
        let written = file.write_all(bytes).and_then(|()| file.sync_all());
        let renamed = written.and_then(|()| check(unsafe { libc::renameat(dir.as_raw_fd(), t.as_ptr(), dir.as_raw_fd(), l.as_ptr()) }).map(drop));
        if renamed.is_err() {
            unsafe { libc::unlinkat(dir.as_raw_fd(), t.as_ptr(), 0) };
        }
        renamed
    }

    pub(crate) fn remove(&self, path: &str) -> io::Result<()> {
        let Some((dir, last)) = self.parent(path, None)? else { return Ok(()) };
        let l = name(last)?;
        // SAFETY: valid C string and an open folder fd.
        match check(unsafe { libc::unlinkat(dir.as_raw_fd(), l.as_ptr(), 0) }) {
            Err(e) if errno(&e) == libc::ENOENT => Ok(()),
            other => other.map(drop),
        }
    }

    /// Remove a folder if it is empty; a folder that is missing or not empty is left alone.
    pub(crate) fn remove_empty_folder(&self, path: &str) -> io::Result<()> {
        let Some((dir, last)) = self.parent(path, None)? else { return Ok(()) };
        let l = name(last)?;
        // SAFETY: valid C string and an open folder fd.
        match check(unsafe { libc::unlinkat(dir.as_raw_fd(), l.as_ptr(), libc::AT_REMOVEDIR) }) {
            Err(e) if matches!(errno(&e), libc::ENOENT | libc::ENOTEMPTY | libc::EEXIST) => Ok(()),
            other => other.map(drop),
        }
    }
}
