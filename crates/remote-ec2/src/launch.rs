//! The box's first boot (cloud-init user data). No long-lived secret is in it: the Tailscale key is one-time,
//! pre-authorised and tagged, filled in at apply from the laptop's Keychain; the binaries are checked against a pinned
//! SHA-256; `claude` comes from Anthropic's signed apt repository and is logged in by the person, on the box.
//!
//! Fail safe: if any step fails the box powers itself off (an EC2 stop, so it bills only its disk), and the idle timer
//! is installed before anything that reaches beyond the box, so a box that came up always stops when idle.

use crate::BoxSpec;

/// Stands in for the one-time Tailscale key in a plan (the plan is shown and may be logged; the key never is).
pub const TAILSCALE_KEY_PLACEHOLDER: &str = "@@TAILSCALE_ONE_TIME_KEY@@";

/// The users the box runs as (08-remote/sandbox.md).
pub const USERS: [&str; 4] = ["cordata", "cordata-egress", "cordata-w", "cordata-claude"];

/// Anthropic's apt repository and signing key (unverified until R1's manual check on a real box).
pub const CLAUDE_APT_KEY_URL: &str = "https://downloads.claude.ai/keys/claude-code.asc";
pub const CLAUDE_APT_REPO: &str = "https://downloads.claude.ai/claude-code/apt/stable";

/// Single-quoted for `sh`.
pub fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn script(spec: &BoxSpec, tailscale_key: &str) -> String {
    let users: String = USERS
        .iter()
        .map(|u| {
            // `cordata` uses the allowlist login shell (`serve-ssh`, R-08); worker/proxy users have no login shell.
            let shell = if *u == "cordata" { "/usr/local/bin/cordata-run" } else { "/usr/sbin/nologin" };
            format!("id -u {u} >/dev/null 2>&1 || useradd --system --create-home --shell {shell} {u}\n")
        })
        .collect();
    format!(
        "#!/bin/sh\n# Cordata box: first boot (harness RFC R1). No long-lived secret is in this file.\nset -eu\n\
         # Any failure powers the box off: an EC2 stop, so a half-built box bills only its disk.\n\
         trap 'systemctl poweroff' EXIT\n\n\
         # 1. users\n{users}\n\
         # 2. cordata's musl binaries, checked against the pinned SHA-256\n\
         curl -fsSL -o /tmp/cordata.tar.gz {url}\n\
         echo {sha}'  /tmp/cordata.tar.gz' | sha256sum -c -\n\
         tar -xzf /tmp/cordata.tar.gz -C /usr/local/bin && rm /tmp/cordata.tar.gz\n\n\
         # 3. the idle timer first: {idle} min idle and the box powers off (an EC2 stop)\n\
         /usr/local/bin/cordata-run install-box --idle-min {idle} --system-dir /etc/systemd/system --user-dir /home/cordata/.config/systemd/user\n\
         chown -R cordata:cordata /home/cordata/.config\n\
         systemctl daemon-reload\n\
         systemctl enable --now cordata-idle.timer\n\
         loginctl enable-linger cordata\n\
         # every run that has not ended comes back at boot\n\
         systemctl --user -M cordata@ daemon-reload\n\
         systemctl --user -M cordata@ enable cordata-remote.target\n\n\
         # 4. tailscale, with a one-time, pre-authorised, tagged key and Tailscale SSH enabled (R-08)\n\
         curl -fsSL https://tailscale.com/install.sh | sh\n\
         tailscale up --ssh --auth-key={key} --hostname={host} --advertise-tags=tag:cordata\n\n\
         # 5. claude from Anthropic's signed apt repository (the person logs it in on the box)\n\
         install -d -m 0755 /etc/apt/keyrings\n\
         curl -fsSL {apt_key} -o /etc/apt/keyrings/claude-code.asc\n\
         echo \"deb [signed-by=/etc/apt/keyrings/claude-code.asc] {apt_repo} stable main\" > /etc/apt/sources.list.d/claude-code.list\n\
         apt-get update && apt-get install -y bubblewrap nftables claude-code\n\n\
         # Built: keep running.\n\
         trap - EXIT\n",
        key = quoted(tailscale_key),
        host = quoted(&spec.name),
        url = quoted(&spec.binaries_url),
        sha = quoted(&spec.binaries_sha256),
        idle = spec.idle_stop_min,
        apt_key = quoted(CLAUDE_APT_KEY_URL),
        apt_repo = CLAUDE_APT_REPO,
    )
}
