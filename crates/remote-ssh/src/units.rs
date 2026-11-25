//! The systemd user units a box runs (uid `cordata`, linger on): one templated unit per run, under one target that
//! `default.target` wants, so every run that had not ended comes back at boot as a resume.

/// `~/.config/systemd/user/cordata-run@.service`. No `RuntimeMaxSec`: systemd counts hitting it as a failure, so
/// `Restart=on-failure` would bring the run back every time and it would never be a cap. The cost cap is the idle
/// rule's (a run with no progress for 4 h stops keeping the box up, and the box powers off).
pub fn run_unit(cordata_run: &str) -> String {
    format!(
        "[Unit]\nDescription=Cordata run %i\nPartOf=cordata-remote.target\nStartLimitIntervalSec=300\nStartLimitBurst=5\n\n\
         [Service]\nType=notify\nNotifyAccess=main\nEnvironment=CORDATA_REMOTE_BOX=1\n\
         ExecStart={cordata_run} resume %i --foreground\nRestart=on-failure\nRestartSec=10\nRestartPreventExitStatus=78\n\
         WatchdogSec=60\nTimeoutStopSec=120\nStandardOutput=journal\n\n\
         [Install]\nWantedBy=cordata-remote.target\n"
    )
}

/// `~/.config/systemd/user/cordata-remote.target`.
pub fn target() -> String {
    "[Unit]\nDescription=Cordata remote runs\nWants=default.target\n\n[Install]\nWantedBy=default.target\n".to_owned()
}

/// `/etc/systemd/system/cordata-idle.service` (root): ask the idle rule as uid `cordata`; power off only when it says
/// so (exit 0). The box never needs an AWS credential to stop: shutdown is an EC2 stop.
pub fn idle_service(cordata_run: &str, idle_min: u32) -> String {
    format!(
        "[Unit]\nDescription=Cordata idle stop\n\n[Service]\nType=oneshot\n\
         ExecStart=/bin/sh -c 'runuser -u cordata -- {cordata_run} idle-check --idle-min {idle_min} --decide-only && systemctl poweroff'\n"
    )
}

/// `/etc/systemd/system/cordata-idle.timer` (root): every minute, from five minutes after boot.
pub fn idle_timer() -> String {
    "[Unit]\nDescription=Cordata idle check\n\n[Timer]\nOnBootSec=5min\nOnUnitActiveSec=1min\n\n[Install]\nWantedBy=timers.target\n".to_owned()
}
