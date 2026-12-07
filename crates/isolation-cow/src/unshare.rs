//! A step's clone must not share a writable folder with the project it was cloned from (audit R3). The copy links the
//! dependency and build folders back to the project (cheap, but a worker's `cargo build` or `npm install` then wrote
//! the person's tree, and two parallel steps wrote the same folder). Here each link is replaced, per folder:
//!
//! * **cloned** (`clonefile(2)` of the whole folder, copy-on-write: no data copied, one kernel call; the step keeps
//!   its incremental build): `target`, `build`, `dist`, `.next`, `.turbo`, `.gradle`, and the installed dependencies
//!   `node_modules`, `.venv`, `venv`, `.tox`;
//! * **own, empty** (caches that rebuild themselves): `__pycache__`, `.mypy_cache`, `.pytest_cache`, `.ruff_cache`,
//!   `.cache`, `coverage`, and a build folder that could not be cloned (another volume, not APFS): that step then
//!   builds from scratch;
//! * **kept as a link, read-only** (the worker profile denies writes to the project, `sandbox_seatbelt::worker::
//!   source_lines`): `.idea`, and installed dependencies that could not be cloned (they can be read, not reinstalled).
//!
//! Build time: a clone costs one metadata pass over the folder (a large Rust `target` of ~100k files takes seconds,
//! no data blocks) and discarding the sandbox deletes it; incremental builds stay incremental.

use std::path::Path;

/// Build outputs a step writes and reuses: cloned, else its own empty folder.
const BUILD: [&str; 6] = ["target", "build", "dist", ".next", ".turbo", ".gradle"];
/// Installed dependencies: cloned, else left as a read-only link (an empty one would break every import).
const INSTALLED: [&str; 4] = ["node_modules", ".venv", "venv", ".tox"];

/// What became of the linked folders in `root`: `(cloned, own, kept)` relative paths.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Unshared {
    pub cloned: Vec<String>,
    pub own: Vec<String>,
    pub kept: Vec<String>,
}

/// Replaces each link in `root` that points at the same folder in `source` (`linked`, relative paths; the top-level
/// dependency folders when `linked` is empty) as the module text says. Links the project itself holds (to elsewhere)
/// are left alone.
pub fn unshare(source: &Path, root: &Path, linked: &[String]) -> Unshared {
    let top: Vec<String>;
    let linked = if linked.is_empty() {
        top = crate::DEPENDENCY_DIRS.iter().map(|d| (*d).to_owned()).collect();
        &top[..]
    } else {
        linked
    };
    let mut out = Unshared::default();
    for rel in linked {
        let (link, origin) = (root.join(rel), source.join(rel));
        let ours = std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) && std::fs::read_link(&link).is_ok_and(|t| t == origin);
        let name = Path::new(rel).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !ours || name == ".git" || !origin.is_dir() {
            continue;
        }
        let (build, installed) = (BUILD.contains(&name.as_str()), INSTALLED.contains(&name.as_str()));
        if !build && !installed && name == ".idea" {
            out.kept.push(rel.clone());
            continue;
        }
        if std::fs::remove_file(&link).is_err() {
            out.kept.push(rel.clone());
            continue;
        }
        if (build || installed) && clone_dir(&origin, &link) {
            out.cloned.push(rel.clone());
        } else if installed {
            // Could not clone: back to the read-only link.
            let _ = std::os::unix::fs::symlink(&origin, &link);
            out.kept.push(rel.clone());
        } else if std::fs::create_dir(&link).is_ok() {
            out.own.push(rel.clone());
        }
    }
    out
}

/// `clonefile(2)` of a whole folder (APFS, same volume); `false` anywhere else.
fn clone_dir(src: &Path, dst: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let (Ok(s), Ok(d)) = (std::ffi::CString::new(src.as_os_str().as_bytes()), std::ffi::CString::new(dst.as_os_str().as_bytes())) else {
            return false;
        };
        // SAFETY: both pointers are valid NUL-terminated strings for the call; CLONE_NOFOLLOW (1) never follows a link.
        unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 1) == 0 }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (src, dst);
        false
    }
}

#[cfg(test)]
mod tests {
    /// R3: a step's build and dependency folders are its own, so writing them leaves the project's untouched.
    #[test]
    fn a_clone_shares_no_writable_folder_with_its_project() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        for d in ["src", "target/debug", "node_modules/left-pad", "sub/__pycache__", ".idea"] {
            std::fs::create_dir_all(project.join(d)).unwrap();
        }
        std::fs::write(project.join("target/debug/out"), "build").unwrap();
        std::fs::write(project.join("node_modules/left-pad/index.js"), "pad").unwrap();
        std::fs::write(project.join("sub/__pycache__/m.pyc"), "pyc").unwrap();
        std::fs::write(project.join("src/lib.rs"), "fn x() {}").unwrap();
        let sandbox = crate::create(&project, Some(dir.path()), "u", &[], crate::MAX_FILES).unwrap();
        let root = &sandbox.root;
        for rel in ["target", "node_modules", "sub/__pycache__"] {
            assert!(!std::fs::symlink_metadata(root.join(rel)).unwrap().file_type().is_symlink(), "{rel} is still a link");
        }
        assert!(std::fs::symlink_metadata(root.join(".idea")).unwrap().file_type().is_symlink(), "editor settings stay linked");
        if cfg!(target_os = "macos") {
            assert_eq!(std::fs::read_to_string(root.join("target/debug/out")).unwrap(), "build", "the build is cloned, not emptied");
            assert_eq!(std::fs::read_to_string(root.join("node_modules/left-pad/index.js")).unwrap(), "pad");
        }
        std::fs::write(root.join("target/debug/out"), "step").unwrap();
        assert_eq!(std::fs::read_to_string(project.join("target/debug/out")).unwrap(), "build", "the project's build is untouched");
        assert!(std::fs::read_dir(root.join("sub/__pycache__")).unwrap().next().is_none(), "a cache starts empty");
        sandbox.discard();
        assert!(project.join("target/debug/out").exists() && project.join("node_modules/left-pad/index.js").exists(), "discarding the clone keeps the project's");
    }
}
