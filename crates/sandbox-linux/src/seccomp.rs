//! Pure-Rust seccomp-BPF syscall filter table and BPF bytecode generator.
//!
//! Enforces `PR_SET_NO_NEW_PRIVS` and denies dangerous syscalls/families (`io_uring`, `AF_VSOCK`, new `AF_UNIX`
//! sockets when bridged, `ptrace`, `mount`, `bpf`, `keyctl`, module/kexec) with `EPERM`, failing closed on an
//! unexpected architecture (`SECCOMP_RET_KILL_PROCESS`).
//!
//! Pure functions build the named syscall table and `SockFilter` instructions on any host OS (including macOS), so
//! golden tests verify both `x86_64` and `aarch64` tables offline.

/// Linux `AUDIT_ARCH_X86_64` (`EM_X86_64 | __AUDIT_ARCH_64BIT | __AUDIT_ARCH_LE`).
pub const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
/// Linux `AUDIT_ARCH_AARCH64` (`EM_AARCH64 | __AUDIT_ARCH_64BIT | __AUDIT_ARCH_LE`).
pub const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;

/// Linux socket families filtered on `socket(domain, type, protocol)`.
pub const LINUX_AF_UNIX: u64 = 1;
pub const LINUX_AF_VSOCK: u64 = 40;

/// Seccomp return actions.
pub const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
pub const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
pub const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;

/// Classic BPF instruction classes/modes (`<linux/bpf_common.h>`).
const BPF_LD: u16 = 0x00;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_JMP: u16 = 0x05;
const BPF_JEQ: u16 = 0x10;
const BPF_K: u16 = 0x00;
const BPF_RET: u16 = 0x06;

/// Offsets inside `struct seccomp_data`.
const SECCOMP_DATA_NR_OFFSET: u32 = 0;
const SECCOMP_DATA_ARCH_OFFSET: u32 = 4;
const SECCOMP_DATA_ARG0_LO_OFFSET: u32 = 16;
const SECCOMP_DATA_ARG0_HI_OFFSET: u32 = 20;

/// One classic BPF instruction (`struct sock_filter`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SockFilter {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

impl SockFilter {
    pub const fn stmt(code: u16, k: u32) -> Self {
        Self { code, jt: 0, jf: 0, k }
    }

    pub const fn jump(code: u16, k: u32, jt: u8, jf: u8) -> Self {
        Self { code, jt, jf, k }
    }
}

/// Target CPU architecture for syscall numbering and `seccomp_data.arch` verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeccompArch {
    X8664,
    Aarch64,
}

impl SeccompArch {
    pub const fn audit_arch(self) -> u32 {
        match self {
            Self::X8664 => AUDIT_ARCH_X86_64,
            Self::Aarch64 => AUDIT_ARCH_AARCH64,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::X8664 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }

    /// The compiled target architecture, or `None` if not x86_64/aarch64.
    pub const fn current() -> Option<Self> {
        if cfg!(target_arch = "x86_64") {
            Some(Self::X8664)
        } else if cfg!(target_arch = "aarch64") {
            Some(Self::Aarch64)
        } else {
            None
        }
    }
}

/// Configuration for the seccomp deny policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeccompPolicy {
    pub arch: SeccompArch,
    pub deny_io_uring: bool,
    pub deny_af_vsock: bool,
    pub deny_new_af_unix: bool,
    pub deny_ptrace: bool,
    pub deny_mount: bool,
    pub deny_bpf: bool,
    pub deny_keyctl: bool,
    pub deny_module_and_kexec: bool,
    /// Errno returned by denied syscalls (defaults to `EPERM` = 1).
    pub errno: u16,
}

impl SeccompPolicy {
    /// Default strict worker policy for `arch`: denies `io_uring`, `AF_VSOCK`, new `AF_UNIX`, `ptrace`, `mount`,
    /// `bpf`, `keyctl`, and module/kexec syscalls with `EPERM`.
    pub const fn strict(arch: SeccompArch) -> Self {
        Self {
            arch,
            deny_io_uring: true,
            deny_af_vsock: true,
            deny_new_af_unix: true,
            deny_ptrace: true,
            deny_mount: true,
            deny_bpf: true,
            deny_keyctl: true,
            deny_module_and_kexec: true,
            errno: 1, // EPERM on all Linux architectures
        }
    }
}

/// Human-inspectable entry in the seccomp deny table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyscallRule {
    pub category: &'static str,
    pub syscall: &'static str,
    pub nr: u32,
    pub arg0: Option<(&'static str, u64)>,
}

struct ArchSyscalls {
    ptrace: u32,
    process_vm_readv: u32,
    process_vm_writev: u32,
    mount: u32,
    umount2: u32,
    pivot_root: u32,
    open_tree: u32,
    move_mount: u32,
    fsopen: u32,
    fsmount: u32,
    bpf: u32,
    keyctl: u32,
    add_key: u32,
    request_key: u32,
    io_uring_setup: u32,
    io_uring_enter: u32,
    io_uring_register: u32,
    init_module: u32,
    finit_module: u32,
    delete_module: u32,
    kexec_load: u32,
    kexec_file_load: u32,
    socket: u32,
}

const X86_64_SYSCALLS: ArchSyscalls = ArchSyscalls {
    ptrace: 101,
    process_vm_readv: 310,
    process_vm_writev: 311,
    mount: 165,
    umount2: 166,
    pivot_root: 155,
    open_tree: 428,
    move_mount: 429,
    fsopen: 430,
    fsmount: 432,
    bpf: 321,
    keyctl: 250,
    add_key: 248,
    request_key: 249,
    io_uring_setup: 425,
    io_uring_enter: 426,
    io_uring_register: 427,
    init_module: 175,
    finit_module: 313,
    delete_module: 176,
    kexec_load: 246,
    kexec_file_load: 320,
    socket: 41,
};

const AARCH64_SYSCALLS: ArchSyscalls = ArchSyscalls {
    ptrace: 117,
    process_vm_readv: 270,
    process_vm_writev: 271,
    mount: 40,
    umount2: 39,
    pivot_root: 41,
    open_tree: 428,
    move_mount: 429,
    fsopen: 430,
    fsmount: 432,
    bpf: 280,
    keyctl: 219,
    add_key: 217,
    request_key: 218,
    io_uring_setup: 425,
    io_uring_enter: 426,
    io_uring_register: 427,
    init_module: 105,
    finit_module: 273,
    delete_module: 106,
    kexec_load: 104,
    kexec_file_load: 294,
    socket: 198,
};

const fn arch_syscalls(arch: SeccompArch) -> &'static ArchSyscalls {
    match arch {
        SeccompArch::X8664 => &X86_64_SYSCALLS,
        SeccompArch::Aarch64 => &AARCH64_SYSCALLS,
    }
}

/// Builds the ordered deny table for `policy`.
pub fn syscall_table(policy: &SeccompPolicy) -> Vec<SyscallRule> {
    let s = arch_syscalls(policy.arch);
    let mut rules = Vec::new();
    let mut push = |category: &'static str, syscall: &'static str, nr: u32| {
        rules.push(SyscallRule { category, syscall, nr, arg0: None });
    };
    if policy.deny_io_uring {
        push("io_uring", "io_uring_setup", s.io_uring_setup);
        push("io_uring", "io_uring_enter", s.io_uring_enter);
        push("io_uring", "io_uring_register", s.io_uring_register);
    }
    if policy.deny_ptrace {
        push("ptrace", "ptrace", s.ptrace);
        push("ptrace", "process_vm_readv", s.process_vm_readv);
        push("ptrace", "process_vm_writev", s.process_vm_writev);
    }
    if policy.deny_mount {
        push("mount", "mount", s.mount);
        push("mount", "umount2", s.umount2);
        push("mount", "pivot_root", s.pivot_root);
        push("mount", "open_tree", s.open_tree);
        push("mount", "move_mount", s.move_mount);
        push("mount", "fsopen", s.fsopen);
        push("mount", "fsmount", s.fsmount);
    }
    if policy.deny_bpf {
        push("bpf", "bpf", s.bpf);
    }
    if policy.deny_keyctl {
        push("keyctl", "keyctl", s.keyctl);
        push("keyctl", "add_key", s.add_key);
        push("keyctl", "request_key", s.request_key);
    }
    if policy.deny_module_and_kexec {
        push("kernel", "init_module", s.init_module);
        push("kernel", "finit_module", s.finit_module);
        push("kernel", "delete_module", s.delete_module);
        push("kernel", "kexec_load", s.kexec_load);
        push("kernel", "kexec_file_load", s.kexec_file_load);
    }
    if policy.deny_af_vsock {
        rules.push(SyscallRule { category: "socket", syscall: "socket", nr: s.socket, arg0: Some(("AF_VSOCK", LINUX_AF_VSOCK)) });
    }
    if policy.deny_new_af_unix {
        rules.push(SyscallRule { category: "socket", syscall: "socket", nr: s.socket, arg0: Some(("AF_UNIX", LINUX_AF_UNIX)) });
    }
    rules
}

/// Renders the seccomp syscall table as a deterministic human-readable specification for golden tests and diagnostics.
pub fn render_table(policy: &SeccompPolicy) -> String {
    let mut out = format!("arch={} errno={}\n", policy.arch.name(), policy.errno);
    for r in syscall_table(policy) {
        match r.arg0 {
            Some((arg_name, val)) => {
                out.push_str(&format!("{}: {}({}) arg0={} ({})\n", r.category, r.syscall, r.nr, arg_name, val));
            }
            None => {
                out.push_str(&format!("{}: {}({})\n", r.category, r.syscall, r.nr));
            }
        }
    }
    out
}

/// Compiles `policy` into a classic BPF filter (`Vec<SockFilter>`).
pub fn build_bpf(policy: &SeccompPolicy) -> Vec<SockFilter> {
    let rules = syscall_table(policy);
    let unconditional: Vec<u32> = rules.iter().filter(|r| r.arg0.is_none()).map(|r| r.nr).collect();
    let conditional: Vec<(u32, u64)> = rules.iter().filter_map(|r| r.arg0.map(|(_, v)| (r.nr, v))).collect();

    // Layout:
    // [0] LD arch
    // [1] JEQ audit_arch -> +1 else +0
    // [2] RET KILL_PROCESS
    // [3] LD nr
    // [4 .. 4+U] JEQ nr -> jump to deny_idx, else +0
    // [4+U .. 4+U+6*C] for each (nr, arg0):
    //     LD nr
    //     JEQ nr -> +0, jf = 4  (skips the 4 instructions checking arg0)
    //     LD arg0_hi
    //     JEQ hi -> +0, jf = 2
    //     LD arg0_lo
    //     JEQ lo -> jump to deny_idx, jf = 0
    // [allow_idx] RET ALLOW
    // [deny_idx]  RET ERRNO | errno
    let u_len = unconditional.len();
    let c_len = conditional.len();
    let allow_idx = 4 + u_len + c_len * 6;
    let deny_idx = allow_idx + 1;

    let mut prog = Vec::with_capacity(deny_idx + 1);
    prog.push(SockFilter::stmt(BPF_LD | BPF_W | BPF_ABS, SECCOMP_DATA_ARCH_OFFSET));
    prog.push(SockFilter::jump(BPF_JMP | BPF_JEQ | BPF_K, policy.arch.audit_arch(), 1, 0));
    prog.push(SockFilter::stmt(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS));
    prog.push(SockFilter::stmt(BPF_LD | BPF_W | BPF_ABS, SECCOMP_DATA_NR_OFFSET));

    for nr in unconditional {
        let cur = prog.len();
        let jt = u8::try_from(deny_idx - (cur + 1)).expect("seccomp BPF jump fits u8");
        prog.push(SockFilter::jump(BPF_JMP | BPF_JEQ | BPF_K, nr, jt, 0));
    }

    for (nr, arg0) in conditional {
        let hi = (arg0 >> 32) as u32;
        let lo = (arg0 & 0xFFFF_FFFF) as u32;
        // Reload `nr` into A since an earlier conditional check may have overwritten A with `arg0`.
        prog.push(SockFilter::stmt(BPF_LD | BPF_W | BPF_ABS, SECCOMP_DATA_NR_OFFSET));
        // If nr != rule.nr, skip the remaining 4 arg0 instructions (jf = 4).
        prog.push(SockFilter::jump(BPF_JMP | BPF_JEQ | BPF_K, nr, 0, 4));
        prog.push(SockFilter::stmt(BPF_LD | BPF_W | BPF_ABS, SECCOMP_DATA_ARG0_HI_OFFSET));
        prog.push(SockFilter::jump(BPF_JMP | BPF_JEQ | BPF_K, hi, 0, 2));
        prog.push(SockFilter::stmt(BPF_LD | BPF_W | BPF_ABS, SECCOMP_DATA_ARG0_LO_OFFSET));
        let cur = prog.len();
        let jt = u8::try_from(deny_idx - (cur + 1)).expect("seccomp BPF jump fits u8");
        prog.push(SockFilter::jump(BPF_JMP | BPF_JEQ | BPF_K, lo, jt, 0));
    }

    assert_eq!(prog.len(), allow_idx);
    prog.push(SockFilter::stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    prog.push(SockFilter::stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | u32::from(policy.errno)));
    prog
}

/// Serializes `filters` to raw bytes suitable for `bwrap --seccomp <fd>`.
pub fn bpf_bytes(filters: &[SockFilter]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(std::mem::size_of_val(filters));
    for f in filters {
        bytes.extend_from_slice(&f.code.to_ne_bytes());
        bytes.push(f.jt);
        bytes.push(f.jf);
        bytes.extend_from_slice(&f.k.to_ne_bytes());
    }
    bytes
}

/// Applies `PR_SET_NO_NEW_PRIVS` and installs the compiled seccomp BPF filter on the calling thread/process.
#[cfg(target_os = "linux")]
pub fn apply_seccomp(policy: &SeccompPolicy) -> Result<(), String> {
    // SAFETY: PR_SET_NO_NEW_PRIVS with (1, 0, 0, 0) sets the calling task's no_new_privs bit.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(format!("prctl(PR_SET_NO_NEW_PRIVS) failed: {}", std::io::Error::last_os_error()));
    }
    let filters = build_bpf(policy);
    let mut libc_filters: Vec<libc::sock_filter> = filters
        .iter()
        .map(|f| libc::sock_filter { code: f.code, jt: f.jt, jf: f.jf, k: f.k })
        .collect();
    let prog = libc::sock_fprog {
        len: u16::try_from(libc_filters.len()).map_err(|_| "seccomp BPF filter too large".to_owned())?,
        filter: libc_filters.as_mut_ptr(),
    };
    // SAFETY: `prog` points to `libc_filters` which stays alive for the duration of `prctl`.
    if unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &prog) } != 0 {
        return Err(format!("prctl(PR_SET_SECCOMP) failed: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Probes whether seccomp filter mode is supported by the host kernel.
#[cfg(target_os = "linux")]
pub fn probe_seccomp() -> Result<(), String> {
    // `PR_GET_SECCOMP` returns 0 (disabled) or 2 (filter), or -1 with EINVAL if kernel lacks CONFIG_SECCOMP.
    // SAFETY: PR_GET_SECCOMP takes no pointer arguments.
    let rc = unsafe { libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0) };
    if rc < 0 {
        return Err(format!("kernel seccomp unavailable: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn probe_seccomp() -> Result<(), String> {
    Err("seccomp is only available on Linux".into())
}

// Compile-time cross-check on aarch64-unknown-linux-gnu against `libc::SYS_*` constants.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const _: () = {
    assert!(AARCH64_SYSCALLS.ptrace as i64 == libc::SYS_ptrace);
    assert!(AARCH64_SYSCALLS.mount as i64 == libc::SYS_mount);
    assert!(AARCH64_SYSCALLS.umount2 as i64 == libc::SYS_umount2);
    assert!(AARCH64_SYSCALLS.pivot_root as i64 == libc::SYS_pivot_root);
    assert!(AARCH64_SYSCALLS.bpf as i64 == libc::SYS_bpf);
    assert!(AARCH64_SYSCALLS.keyctl as i64 == libc::SYS_keyctl);
    assert!(AARCH64_SYSCALLS.io_uring_setup as i64 == libc::SYS_io_uring_setup);
    assert!(AARCH64_SYSCALLS.io_uring_enter as i64 == libc::SYS_io_uring_enter);
    assert!(AARCH64_SYSCALLS.io_uring_register as i64 == libc::SYS_io_uring_register);
    assert!(AARCH64_SYSCALLS.socket as i64 == libc::SYS_socket);
    assert!(LINUX_AF_UNIX as i32 == libc::AF_UNIX);
    assert!(LINUX_AF_VSOCK as i32 == libc::AF_VSOCK);
};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const _: () = {
    assert!(X86_64_SYSCALLS.ptrace as i64 == libc::SYS_ptrace);
    assert!(X86_64_SYSCALLS.mount as i64 == libc::SYS_mount);
    assert!(X86_64_SYSCALLS.umount2 as i64 == libc::SYS_umount2);
    assert!(X86_64_SYSCALLS.pivot_root as i64 == libc::SYS_pivot_root);
    assert!(X86_64_SYSCALLS.bpf as i64 == libc::SYS_bpf);
    assert!(X86_64_SYSCALLS.keyctl as i64 == libc::SYS_keyctl);
    assert!(X86_64_SYSCALLS.io_uring_setup as i64 == libc::SYS_io_uring_setup);
    assert!(X86_64_SYSCALLS.io_uring_enter as i64 == libc::SYS_io_uring_enter);
    assert!(X86_64_SYSCALLS.io_uring_register as i64 == libc::SYS_io_uring_register);
    assert!(X86_64_SYSCALLS.socket as i64 == libc::SYS_socket);
    assert!(LINUX_AF_UNIX as i32 == libc::AF_UNIX);
    assert!(LINUX_AF_VSOCK as i32 == libc::AF_VSOCK);
};

#[cfg(test)]
mod tests {
    use super::*;

    /// Pure-Rust classic BPF VM over `seccomp_data` so every jump offset is verified on macOS too.
    fn eval_bpf(prog: &[SockFilter], arch: u32, nr: u32, arg0: u64) -> u32 {
        let mut pc = 0usize;
        let mut a = 0u32;
        loop {
            let insn = prog[pc];
            match insn.code {
                c if c == (BPF_LD | BPF_W | BPF_ABS) => {
                    a = match insn.k {
                        SECCOMP_DATA_NR_OFFSET => nr,
                        SECCOMP_DATA_ARCH_OFFSET => arch,
                        SECCOMP_DATA_ARG0_LO_OFFSET => (arg0 & 0xFFFF_FFFF) as u32,
                        SECCOMP_DATA_ARG0_HI_OFFSET => (arg0 >> 32) as u32,
                        other => panic!("unexpected seccomp_data offset {other}"),
                    };
                    pc += 1;
                }
                c if c == (BPF_JMP | BPF_JEQ | BPF_K) => {
                    let jump = if a == insn.k { insn.jt } else { insn.jf };
                    pc += 1 + usize::from(jump);
                }
                c if c == (BPF_RET | BPF_K) => return insn.k,
                other => panic!("unexpected BPF opcode {other:#x}"),
            }
        }
    }

    #[test]
    fn bpf_enforces_arch_and_denies_expected_syscalls() {
        for arch in [SeccompArch::X8664, SeccompArch::Aarch64] {
            let policy = SeccompPolicy::strict(arch);
            let prog = build_bpf(&policy);
            let s = arch_syscalls(arch);
            let eperm = SECCOMP_RET_ERRNO | 1;

            // Wrong arch fails closed with KILL_PROCESS.
            let other_arch = match arch {
                SeccompArch::X8664 => AUDIT_ARCH_AARCH64,
                SeccompArch::Aarch64 => AUDIT_ARCH_X86_64,
            };
            assert_eq!(eval_bpf(&prog, other_arch, 0, 0), SECCOMP_RET_KILL_PROCESS);

            // Denied syscalls return EPERM.
            for nr in [s.io_uring_setup, s.io_uring_enter, s.ptrace, s.mount, s.bpf, s.keyctl, s.init_module] {
                assert_eq!(eval_bpf(&prog, arch.audit_arch(), nr, 0), eperm, "arch={} nr={nr}", arch.name());
            }

            // socket() blocks AF_VSOCK and AF_UNIX, allows AF_INET (2).
            assert_eq!(eval_bpf(&prog, arch.audit_arch(), s.socket, LINUX_AF_VSOCK), eperm);
            assert_eq!(eval_bpf(&prog, arch.audit_arch(), s.socket, LINUX_AF_UNIX), eperm);
            assert_eq!(eval_bpf(&prog, arch.audit_arch(), s.socket, 2), SECCOMP_RET_ALLOW);

            // Benign syscall (e.g., write = 1 on x86_64 / 64 on aarch64) is allowed.
            assert_eq!(eval_bpf(&prog, arch.audit_arch(), 9999, 0), SECCOMP_RET_ALLOW);
        }
    }
}
