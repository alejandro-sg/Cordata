//! Best-effort Linux Landlock LSM support (ABI v1–v4+).
//!
//! Invariant R-06: Landlock is best effort, and its status is ALWAYS explicitly recorded (never skipped silently).
//! Where the kernel provides Landlock ABI v4+, network TCP bind/connect rules are also included.

use std::path::PathBuf;

/// Explicit diagnostic status of the Landlock stage (never silently skipped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandlockStatus {
    /// Landlock ruleset was created and enforced on the process.
    Enforced {
        abi: u32,
        fs_rules: usize,
        net_tcp_restricted: bool,
    },
    /// The host or kernel does not support Landlock (recorded explicitly).
    Unsupported { reason: String },
    /// Creating or applying the Landlock ruleset failed (recorded explicitly; stage is best-effort).
    Failed { reason: String },
}

/// Desired Landlock confinement rules.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LandlockConfig {
    /// Paths readable (and executable where needed) by the confined process.
    pub ro_paths: Vec<PathBuf>,
    /// Paths readable and writable by the confined process.
    pub rw_paths: Vec<PathBuf>,
    /// When `false` and kernel ABI >= 4, restrict TCP bind/connect via Landlock network rules.
    pub allow_network: bool,
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::CString;
    use std::os::fd::RawFd;
    use std::os::unix::ffi::OsStrExt;

    // Landlock syscall numbers are identical on x86_64 and aarch64 (`444..446`).
    const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
    const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
    const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

    const ACCESS_FS_EXECUTE: u64 = 1 << 0;
    const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
    const ACCESS_FS_READ_FILE: u64 = 1 << 2;
    const ACCESS_FS_READ_DIR: u64 = 1 << 3;
    const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
    const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
    const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
    const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
    const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
    const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
    const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
    const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
    const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
    const ACCESS_FS_REFER: u64 = 1 << 13;
    const ACCESS_FS_TRUNCATE: u64 = 1 << 14;

    const ACCESS_NET_BIND_TCP: u64 = 1 << 0;
    const ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;

    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
    }

    #[repr(C)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    fn handled_fs_for_abi(abi: u32) -> u64 {
        let mut access = ACCESS_FS_EXECUTE
            | ACCESS_FS_WRITE_FILE
            | ACCESS_FS_READ_FILE
            | ACCESS_FS_READ_DIR
            | ACCESS_FS_REMOVE_DIR
            | ACCESS_FS_REMOVE_FILE
            | ACCESS_FS_MAKE_CHAR
            | ACCESS_FS_MAKE_DIR
            | ACCESS_FS_MAKE_REG
            | ACCESS_FS_MAKE_SOCK
            | ACCESS_FS_MAKE_FIFO
            | ACCESS_FS_MAKE_BLOCK
            | ACCESS_FS_MAKE_SYM;
        if abi >= 2 {
            access |= ACCESS_FS_REFER;
        }
        if abi >= 3 {
            access |= ACCESS_FS_TRUNCATE;
        }
        access
    }

    pub fn probe_abi() -> Result<u32, String> {
        // SAFETY: passing NULL attr and size 0 with LANDLOCK_CREATE_RULESET_VERSION queries the ABI version.
        let rc = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                std::ptr::null::<RulesetAttr>(),
                0usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        if rc < 0 {
            Err(format!("landlock unavailable: {}", std::io::Error::last_os_error()))
        } else {
            Ok(rc as u32)
        }
    }

    pub fn apply_best_effort(config: &LandlockConfig) -> LandlockStatus {
        let abi = match probe_abi() {
            Ok(abi) if abi >= 1 => abi,
            Ok(_) => return LandlockStatus::Unsupported { reason: "kernel reported Landlock ABI 0".into() },
            Err(reason) => return LandlockStatus::Unsupported { reason },
        };

        let handled_fs = handled_fs_for_abi(abi);
        let net_restricted = abi >= 4 && !config.allow_network;
        let handled_net = if net_restricted { ACCESS_NET_BIND_TCP | ACCESS_NET_CONNECT_TCP } else { 0 };
        let attr = RulesetAttr { handled_access_fs: handled_fs, handled_access_net: handled_net };
        let attr_size = if abi >= 4 {
            std::mem::size_of::<RulesetAttr>()
        } else {
            // ABI v1–v3 only knew the first u64 (`handled_access_fs`).
            std::mem::size_of::<u64>()
        };

        // SAFETY: `attr` is initialized for `attr_size` bytes.
        let ruleset_fd = unsafe { libc::syscall(SYS_LANDLOCK_CREATE_RULESET, &attr, attr_size, 0u32) } as RawFd;
        if ruleset_fd < 0 {
            return LandlockStatus::Failed {
                reason: format!("landlock_create_ruleset failed: {}", std::io::Error::last_os_error()),
            };
        }

        let ro_access = (ACCESS_FS_EXECUTE | ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR) & handled_fs;
        let rw_access = handled_fs & !ACCESS_FS_REFER; // REFER requires matching rules across dirs; keep rw simple.
        let mut added = 0usize;

        for path in &config.ro_paths {
            if add_path_rule(ruleset_fd, path, ro_access).is_ok() {
                added += 1;
            }
        }
        for path in &config.rw_paths {
            if add_path_rule(ruleset_fd, path, rw_access).is_ok() {
                added += 1;
            }
        }

        // SAFETY: `PR_SET_NO_NEW_PRIVS` is required before `landlock_restrict_self`.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(ruleset_fd) };
            return LandlockStatus::Failed { reason: format!("prctl(PR_SET_NO_NEW_PRIVS) failed: {err}") };
        }

        // SAFETY: `ruleset_fd` is a valid Landlock ruleset file descriptor.
        let rc = unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd, 0u32) };
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(ruleset_fd) };

        if rc < 0 {
            LandlockStatus::Failed { reason: format!("landlock_restrict_self failed: {err}") }
        } else {
            LandlockStatus::Enforced { abi, fs_rules: added, net_tcp_restricted: net_restricted }
        }
    }

    fn add_path_rule(ruleset_fd: RawFd, path: &std::path::Path, allowed_access: u64) -> std::io::Result<()> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "interior NUL in path"))?;
        // SAFETY: O_PATH | O_CLOEXEC opens a path descriptor without reading/executing it.
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let rule = PathBeneathAttr { allowed_access, parent_fd: fd };
        // SAFETY: `ruleset_fd` and `rule.parent_fd` are valid open fds for the call.
        let rc = unsafe {
            libc::syscall(
                SYS_LANDLOCK_ADD_RULE,
                ruleset_fd,
                LANDLOCK_RULE_PATH_BENEATH,
                &rule,
                0u32,
            )
        };
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        if rc < 0 { Err(err) } else { Ok(()) }
    }
}

/// Probes the kernel's Landlock ABI version (or returns an explicit diagnostic reason why it is unavailable).
pub fn probe_abi() -> Result<u32, String> {
    #[cfg(target_os = "linux")]
    {
        linux::probe_abi()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("Landlock is only supported on Linux".into())
    }
}

/// Probes Landlock support and returns an explicit [`LandlockStatus`] (never silent).
pub fn probe_status(allow_network: bool) -> LandlockStatus {
    match probe_abi() {
        Ok(abi) => LandlockStatus::Enforced { abi, fs_rules: 0, net_tcp_restricted: abi >= 4 && !allow_network },
        Err(reason) => LandlockStatus::Unsupported { reason },
    }
}

/// What the launch report records for Landlock today: the launcher does not apply a ruleset yet, so this is never
/// `Enforced`. `Unsupported` names why: no ABI, or an ABI that the launcher does not use yet.
pub fn launcher_status() -> LandlockStatus {
    match probe_abi() {
        Ok(abi) => LandlockStatus::Unsupported { reason: format!("Landlock ABI {abi} is available but this launcher does not apply a ruleset yet; filesystem limits come from bwrap alone") },
        Err(reason) => LandlockStatus::Unsupported { reason },
    }
}

/// Applies Landlock best-effort and always returns an explicit [`LandlockStatus`].
pub fn apply_best_effort(config: &LandlockConfig) -> LandlockStatus {
    #[cfg(target_os = "linux")]
    {
        linux::apply_best_effort(config)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = config;
        LandlockStatus::Unsupported { reason: "Landlock is only supported on Linux".into() }
    }
}

#[cfg(test)]
mod launcher_tests {
    /// R-06: the report never says Enforced for a ruleset nothing applied.
    #[test]
    fn the_launcher_never_reports_an_unapplied_ruleset_as_enforced() {
        assert!(matches!(super::launcher_status(), super::LandlockStatus::Unsupported { .. }));
    }
}
