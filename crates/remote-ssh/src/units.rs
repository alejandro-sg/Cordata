//! The systemd user units a box runs (uid `cordata`, linger on): one templated unit per run, under one target that
//! `default.target` wants, so every run that had not ended comes back at boot as a resume.

/// `~/.config/systemd/user/cordata-run@.service`.
pub fn run_unit(cordata_run: &str) -> String {
    format!(
        "[Unit]\nDescription=Cordata run %i\nPartOf=cordata-remote.target\n\n[Service]\nType=notify\nNotifyAccess=main\n\
         ExecStart={cordata_run} resume %i --foreground\nRestart=on-failure\nRestartSec=10\nWatchdogSec=60\n\
         TimeoutStopSec=120\nStandardOutput=journal\n\n[Install]\nWantedBy=cordata-remote.target\n"
    )
}

/// `~/.config/systemd/user/cordata-remote.target`.
pub fn target() -> String {
    "[Unit]\nDescription=Cordata remote runs\nWants=default.target\n\n[Install]\nWantedBy=default.target\n".to_owned()
}
