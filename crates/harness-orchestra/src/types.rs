//! Core enums, identifiers, and type-erased task [`Extensions`].

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub use harness_protocol::{RunEvent, RunEventKind, RunState, TERMINAL};

pub type WorkerId = String;
pub type TaskId = String;
pub type RunId = String;
pub type StepId = String;
pub type Scope = Vec<String>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Budget {
    pub max_usd: Option<f64>,
    pub max_tokens: Option<i64>,
}

/// The orchestrator role a worker call runs under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Research,
    Plan,
    Execute,
    Harden,
    Audit,
    Conformance,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Research => "research",
            Self::Plan => "plan",
            Self::Execute => "execute",
            Self::Harden => "harden",
            Self::Audit => "audit",
            Self::Conformance => "conformance",
        }
    }

    /// Whether this role must not modify repository files.
    pub fn is_read_only(self) -> bool {
        !matches!(self, Self::Execute | Self::Harden)
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown role '{0}'")]
pub struct UnknownRole(pub String);

impl FromStr for Role {
    type Err = UnknownRole;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "research" => Ok(Self::Research),
            "plan" => Ok(Self::Plan),
            "execute" => Ok(Self::Execute),
            "harden" => Ok(Self::Harden),
            "audit" => Ok(Self::Audit),
            "conformance" => Ok(Self::Conformance),
            other => Err(UnknownRole(other.to_owned())),
        }
    }
}

/// The lifecycle status of a step in a plan (legacy persisted strings plus recovery states).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    #[default]
    Pending,
    Running,
    Verifying,
    Parked,
    Crashed,
    Reverted,
    AttemptFailed,
    Recovering,
    Escalating,
    RolledBack,
    Paused,
    NeedsReplan,
    Completed,
    Skipped,
    Partial,
    Blocked,
    Failed,
    Cancelled,
    BudgetExhausted,
}

impl StepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Verifying => "verifying",
            Self::Parked => "parked",
            Self::Crashed => "crashed",
            Self::Reverted => "reverted",
            Self::AttemptFailed => "attempt_failed",
            Self::Recovering => "recovering",
            Self::Escalating => "escalating",
            Self::RolledBack => "rolled_back",
            Self::Paused => "paused",
            Self::NeedsReplan => "needs_replan",
            Self::Completed => "completed",
            Self::Skipped => "skipped",
            Self::Partial => "partial",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::BudgetExhausted => "budget_exhausted",
        }
    }

    pub fn is_done(self) -> bool {
        matches!(self, Self::Completed | Self::Skipped)
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Skipped | Self::Failed | Self::Cancelled | Self::BudgetExhausted | Self::NeedsReplan
        )
    }
}

impl fmt::Display for StepStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown step status '{0}'")]
pub struct UnknownStepStatus(pub String);

impl FromStr for StepStatus {
    type Err = UnknownStepStatus;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "verifying" => Ok(Self::Verifying),
            "parked" => Ok(Self::Parked),
            "crashed" => Ok(Self::Crashed),
            "reverted" => Ok(Self::Reverted),
            "attempt_failed" => Ok(Self::AttemptFailed),
            "recovering" => Ok(Self::Recovering),
            "escalating" => Ok(Self::Escalating),
            "rolled_back" => Ok(Self::RolledBack),
            "paused" => Ok(Self::Paused),
            "needs_replan" => Ok(Self::NeedsReplan),
            "completed" | "done" => Ok(Self::Completed),
            "skipped" => Ok(Self::Skipped),
            "partial" => Ok(Self::Partial),
            "blocked" => Ok(Self::Blocked),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "budget_exhausted" => Ok(Self::BudgetExhausted),
            other => Err(UnknownStepStatus(other.to_owned())),
        }
    }
}

/// Type-erased per-task extension map, replacing `bus: Option<BusGrant>` on [`crate::TaskPacket`] so the L2
/// contract never depends on an L3 bus crate.
#[derive(Default, Clone)]
pub struct Extensions {
    map: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl Extensions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert<T: Send + Sync + 'static>(&mut self, value: T) -> Option<Arc<T>> {
        self.map
            .insert(TypeId::of::<T>(), Arc::new(value))
            .and_then(|prev| prev.downcast::<T>().ok())
    }

    pub fn with<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        self.insert(value);
        self
    }

    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.map.get(&TypeId::of::<T>()).and_then(|v| v.downcast_ref::<T>())
    }

    pub fn remove<T: Send + Sync + 'static>(&mut self) -> Option<Arc<T>> {
        self.map
            .remove(&TypeId::of::<T>())
            .and_then(|prev| prev.downcast::<T>().ok())
    }

    pub fn contains<T: Send + Sync + 'static>(&self) -> bool {
        self.map.contains_key(&TypeId::of::<T>())
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }
}

impl fmt::Debug for Extensions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Extensions").field("len", &self.map.len()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_and_step_status_round_trip() {
        for r in [Role::Research, Role::Plan, Role::Execute, Role::Harden, Role::Audit, Role::Conformance] {
            assert_eq!(Role::from_str(r.as_str()).unwrap(), r);
            assert_eq!(serde_json::from_value::<Role>(serde_json::to_value(r).unwrap()).unwrap(), r);
        }
        assert!("wizard".parse::<Role>().is_err());
        assert!(Role::Plan.is_read_only() && Role::Audit.is_read_only() && !Role::Execute.is_read_only() && !Role::Harden.is_read_only());

        for s in [StepStatus::Pending, StepStatus::Running, StepStatus::Completed, StepStatus::Skipped, StepStatus::Partial, StepStatus::Blocked, StepStatus::Failed] {
            assert_eq!(StepStatus::from_str(s.as_str()).unwrap(), s);
            assert_eq!(serde_json::from_value::<StepStatus>(serde_json::to_value(s).unwrap()).unwrap(), s);
        }
        assert!(StepStatus::Completed.is_done() && StepStatus::Skipped.is_done() && !StepStatus::Partial.is_done());
    }

    #[test]
    fn extensions_store_and_retrieve_by_type() {
        #[derive(Debug, PartialEq)]
        struct Grant(&'static str);

        let mut ext = Extensions::new().with(Grant("tok-1"));
        assert_eq!(ext.get::<Grant>(), Some(&Grant("tok-1")));
        assert!(ext.contains::<Grant>());
        assert_eq!(ext.len(), 1);
        let cloned = ext.clone();
        assert_eq!(cloned.get::<Grant>(), Some(&Grant("tok-1")));
        assert_eq!(ext.remove::<Grant>().as_deref(), Some(&Grant("tok-1")));
        assert!(ext.is_empty());
    }
}
