//! A stopped box comes back from the laptop only (harness RFC R4): `cordata remote start` and `run --remote` start the
//! instance, wait for it on the tailnet, push the session's secrets, then resume the parked runs. The box never holds
//! an AWS credential; the phone cannot wake it (accepted). `destroy` refuses while any run has not ended.

use serde_json::{Value, json};

use crate::provisioner::{BoxRecord, Ec2Provisioner, ProvisionError};
use crate::{BoxFuture, Cost, Ec2Api};

/// The box as seen over the tailnet and SSH, from the laptop.
pub trait BoxSession: Send + Sync {
    /// Does the box answer on the tailnet yet?
    fn reachable<'a>(&'a self) -> BoxFuture<'a, bool>;
    /// Push the session's secrets into the box's memory (from the laptop's Keychain).
    fn push_secrets<'a>(&'a self) -> BoxFuture<'a, Result<(), String>>;
    /// Runs that have not ended, and which of them are parked waiting.
    fn open_runs<'a>(&'a self) -> BoxFuture<'a, Result<Vec<(String, bool)>, String>>;
    fn resume<'a>(&'a self, run_id: &'a str) -> BoxFuture<'a, Result<(), String>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeError {
    Provision(ProvisionError),
    /// Started, but never on the tailnet: nothing was pushed.
    Unreachable,
    Secrets(String),
    Runs(String),
    /// `destroy` while these runs have not ended (pass `force` to destroy anyway).
    RunsOpen(Vec<String>),
}

impl std::fmt::Display for WakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Provision(e) => write!(f, "{e}"),
            Self::Unreachable => write!(f, "the box started but never came up on the tailnet; nothing was pushed"),
            Self::Secrets(e) => write!(f, "pushing the session's secrets failed: {e}"),
            Self::Runs(e) => write!(f, "the box's runs: {e}"),
            Self::RunsOpen(runs) => write!(f, "runs have not ended: {} (destroy --force to destroy anyway)", runs.join(", ")),
        }
    }
}

impl std::error::Error for WakeError {}

/// Wake the box: start, wait for the tailnet (`checks` tries, `wait` between them), push secrets, resume what was
/// parked. Returns the runs resumed. Secrets are pushed only to a box that answered; runs resume only after secrets.
pub async fn wake<A: Ec2Api, S: BoxSession>(provisioner: &Ec2Provisioner<A>, record: &BoxRecord, session: &S, checks: u32) -> Result<Vec<String>, WakeError> {
    provisioner.start(record).await.map_err(WakeError::Provision)?;
    let mut up = false;
    for _ in 0..checks.max(1) {
        if session.reachable().await {
            up = true;
            break;
        }
        (provisioner.wait)().await;
    }
    if !up {
        return Err(WakeError::Unreachable);
    }
    session.push_secrets().await.map_err(WakeError::Secrets)?;
    let mut resumed = Vec::new();
    for (run, parked) in session.open_runs().await.map_err(WakeError::Runs)? {
        if parked {
            session.resume(&run).await.map_err(WakeError::Runs)?;
            resumed.push(run);
        }
    }
    Ok(resumed)
}

/// Terminate the box and its disk; refused while a run has not ended unless `force`.
pub async fn destroy_checked<A: Ec2Api, S: BoxSession>(provisioner: &Ec2Provisioner<A>, record: &BoxRecord, session: &S, force: bool) -> Result<(), WakeError> {
    if !force {
        // A box that cannot be asked might hold runs: refuse rather than guess.
        let open = session.open_runs().await.map_err(|e| WakeError::Runs(format!("{e}; cannot tell whether runs are open (destroy --force)")))?;
        if !open.is_empty() {
            return Err(WakeError::RunsOpen(open.into_iter().map(|(r, _)| r).collect()));
        }
    }
    provisioner.destroy(record).await.map_err(WakeError::Provision)
}

/// `remote status`'s cost line for today: running hours at the running rate, plus a day of the disk.
pub fn daily_cost_line(cost: &Cost, running_hours_today: f64) -> String {
    let hours = running_hours_today.clamp(0.0, 24.0);
    let today = hours * cost.per_running_hour + cost.per_stopped_month / 30.0;
    format!("today ~${today:.2} ({hours:.1} h running at ${:.4}/h + disk ${:.2}/day)", cost.per_running_hour, cost.per_stopped_month / 30.0)
}

/// The AWS Budgets alert to create once from the laptop, with admin credentials: a monthly cost budget with an email
/// at 100 % of `limit_usd` (15 by default). The box is never involved.
pub fn budget(limit_usd: f64, email: &str) -> Value {
    json!({
        "Budget": {"BudgetName": "cordata-box", "BudgetType": "COST", "TimeUnit": "MONTHLY", "BudgetLimit": {"Amount": format!("{limit_usd:.2}"), "Unit": "USD"},
                   "CostFilters": {"TagKeyValue": [format!("user:{}${}", crate::TAG_KEY, crate::TAG_VALUE)]}},
        "NotificationsWithSubscribers": [{
            "Notification": {"NotificationType": "ACTUAL", "ComparisonOperator": "GREATER_THAN", "Threshold": 100.0, "ThresholdType": "PERCENTAGE"},
            "Subscribers": [{"SubscriptionType": "EMAIL", "Address": email}]
        }]
    })
}
