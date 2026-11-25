//! Pure-Rust systemd system template unit renderer and cgroup v2 verification (stage 1 & 2 of R0a).
//!
//! Renders `cordata-agent@.service` (`User=cordata-w`) and `cordata-claude@.service` (`User=cordata-claude`) with
//! cgroup memory/swap/task/CPU limits (`MemoryMax`, `MemorySwapMax=0`, `TasksMax=512`, `CPUQuota`, `OOMPolicy=kill`)
//! and strict filesystem hardening (`InaccessiblePaths=/var/lib/cordata`).

use std::path::Path;

/// Cgroup resource limits applied by the systemd system unit (stage 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupLimits {
    /// Hard memory ceiling (e.g., `"2G"`).
    pub memory_max: String,
    /// Swap ceiling — must be `"0"` so swapped worker memory never bypasses OOM enforcement.
    pub memory_swap_max: String,
    /// Maximum tasks/threads in the worker cgroup (design value ~512).
    pub tasks_max: u32,
    /// Optional CPU quota (e.g., `"200%"`).
    pub cpu_quota: Option<String>,
    /// Systemd `OOMPolicy` (`"kill"`).
    pub oom_policy: String,
}

impl Default for CgroupLimits {
    fn default() -> Self {
        Self {
            memory_max: "1.5G".to_owned(),
            memory_swap_max: "0".to_owned(),
            tasks_max: 512,
            cpu_quota: Some("200%".to_owned()),
            oom_policy: "kill".to_owned(),
        }
    }
}

impl CgroupLimits {
    /// Validates cgroup limits fail-closed (R-06).
    pub fn validate(&self) -> Result<(), String> {
        if self.memory_max.trim().is_empty() {
            return Err("cgroup MemoryMax must be configured".into());
        }
        if self.memory_swap_max.trim() != "0" {
            return Err(format!("cgroup MemorySwapMax must be 0, got {}", self.memory_swap_max));
        }
        if self.tasks_max == 0 {
            return Err("cgroup TasksMax must be > 0".into());
        }
        if self.oom_policy.trim() != "kill" {
            return Err(format!("cgroup OOMPolicy must be kill, got {}", self.oom_policy));
        }
        Ok(())
    }
}

/// Specification for rendering a systemd system template unit (`cordata-agent@.service`, `cordata-claude@.service`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemdUnitConfig {
    pub description: String,
    pub user: String,
    pub group: String,
    pub working_directory: String,
    pub exec_start: String,
    pub cgroup: CgroupLimits,
    pub environment: Vec<(String, String)>,
    pub read_write_paths: Vec<String>,
    pub inaccessible_paths: Vec<String>,
}

/// Template preset for native Cordata workers (`cordata-agent@<step>.service`, `User=cordata-w`).
pub fn native_worker_unit(exec_start: impl Into<String>) -> SystemdUnitConfig {
    SystemdUnitConfig {
        description: "Cordata confined native worker (%i)".to_owned(),
        user: "cordata-w".to_owned(),
        group: "cordata-w".to_owned(),
        working_directory: "/srv/cordata/work/%i".to_owned(),
        exec_start: exec_start.into(),
        cgroup: CgroupLimits::default(),
        environment: Vec::new(),
        read_write_paths: vec!["/srv/cordata/work/%i".to_owned()],
        inaccessible_paths: vec!["/var/lib/cordata".to_owned()],
    }
}

/// Template preset for Claude Code workers (`cordata-claude@<step>.service`, `User=cordata-claude`).
pub fn claude_worker_unit(exec_start: impl Into<String>, proxy_port: u16) -> SystemdUnitConfig {
    SystemdUnitConfig {
        description: "Cordata confined Claude worker (%i)".to_owned(),
        user: "cordata-claude".to_owned(),
        group: "cordata-claude".to_owned(),
        working_directory: "/srv/cordata/work/%i".to_owned(),
        exec_start: exec_start.into(),
        cgroup: CgroupLimits::default(),
        environment: vec![("HTTPS_PROXY".to_owned(), format!("http://127.0.0.1:{proxy_port}"))],
        read_write_paths: vec!["/srv/cordata/work/%i".to_owned(), "/home/cordata-claude/.claude".to_owned()],
        inaccessible_paths: vec!["/var/lib/cordata".to_owned()],
    }
}

/// Renders `cfg` into a deterministic systemd `.service` unit file.
pub fn render_unit(cfg: &SystemdUnitConfig) -> Result<String, String> {
    cfg.cgroup.validate()?;
    if cfg.user.trim().is_empty() || cfg.group.trim().is_empty() {
        return Err("systemd unit User and Group must be non-empty".into());
    }
    if cfg.exec_start.trim().is_empty() {
        return Err("systemd unit ExecStart must be non-empty".into());
    }

    let mut lines = vec![
        "[Unit]".to_owned(),
        format!("Description={}", cfg.description),
        "After=network.target".to_owned(),
        String::new(),
        "[Service]".to_owned(),
        "Type=simple".to_owned(),
        format!("User={}", cfg.user),
        format!("Group={}", cfg.group),
        format!("WorkingDirectory={}", cfg.working_directory),
        format!("ExecStart={}", cfg.exec_start),
        format!("MemoryMax={}", cfg.cgroup.memory_max),
        format!("MemorySwapMax={}", cfg.cgroup.memory_swap_max),
        format!("TasksMax={}", cfg.cgroup.tasks_max),
    ];
    if let Some(quota) = &cfg.cgroup.cpu_quota {
        lines.push(format!("CPUQuota={quota}"));
    }
    lines.push(format!("OOMPolicy={}", cfg.cgroup.oom_policy));
    lines.push("NoNewPrivileges=yes".to_owned());
    lines.push("PrivateTmp=yes".to_owned());
    lines.push("ProtectSystem=strict".to_owned());
    if !cfg.read_write_paths.is_empty() {
        lines.push(format!("ReadWritePaths={}", cfg.read_write_paths.join(" ")));
    }
    if !cfg.inaccessible_paths.is_empty() {
        lines.push(format!("InaccessiblePaths={}", cfg.inaccessible_paths.join(" ")));
    }
    for (k, v) in &cfg.environment {
        lines.push(format!("Environment={k}={v}"));
    }
    lines.push(String::new());
    Ok(lines.join("\n"))
}

/// Inspects a cgroup v2 directory (e.g. `/sys/fs/cgroup/system.slice/cordata-agent@s1.service`) to verify that
/// `memory.max` is finite and `memory.swap.max` is `0`.
pub fn verify_cgroup_v2_dir(cgroup_dir: &Path) -> Result<(String, String), String> {
    let mem_max = std::fs::read_to_string(cgroup_dir.join("memory.max"))
        .map_err(|e| format!("cannot read {}/memory.max: {e}", cgroup_dir.display()))?;
    let swap_max = std::fs::read_to_string(cgroup_dir.join("memory.swap.max"))
        .map_err(|e| format!("cannot read {}/memory.swap.max: {e}", cgroup_dir.display()))?;
    let mem_val = mem_max.trim().to_owned();
    let swap_val = swap_max.trim().to_owned();
    if mem_val == "max" || mem_val.is_empty() {
        return Err(format!("cgroup memory.max is uncapped ({mem_val})"));
    }
    if swap_val != "0" {
        return Err(format!("cgroup memory.swap.max must be 0, found {swap_val}"));
    }
    Ok((mem_val, swap_val))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_rejects_nonzero_swap_and_renders_required_cgroup_fields() {
        let mut bad = native_worker_unit("/usr/local/bin/cordata-run worker");
        bad.cgroup.memory_swap_max = "1G".into();
        assert!(render_unit(&bad).is_err());

        let unit = render_unit(&native_worker_unit("/usr/local/bin/cordata-run worker")).unwrap();
        assert!(unit.contains("User=cordata-w\n"));
        assert!(unit.contains("MemoryMax=1.5G\n"));
        assert!(unit.contains("MemorySwapMax=0\n"));
        assert!(unit.contains("TasksMax=512\n"));
        assert!(unit.contains("OOMPolicy=kill\n"));
        assert!(unit.contains("InaccessiblePaths=/var/lib/cordata\n"));
    }

    #[test]
    fn verifies_cgroup_v2_files_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        assert!(verify_cgroup_v2_dir(dir.path()).is_err());
        std::fs::write(dir.path().join("memory.max"), "max\n").unwrap();
        std::fs::write(dir.path().join("memory.swap.max"), "0\n").unwrap();
        assert!(verify_cgroup_v2_dir(dir.path()).is_err());
        std::fs::write(dir.path().join("memory.max"), "2147483648\n").unwrap();
        assert_eq!(
            verify_cgroup_v2_dir(dir.path()).unwrap(),
            ("2147483648".to_owned(), "0".to_owned())
        );
    }
}
