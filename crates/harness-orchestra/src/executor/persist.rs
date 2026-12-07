//! Saving a step's state to the run's record while the run goes on (audit R2, R9): when it starts, parks and ends.
//!
//! Only the stored plan's copy of that one step is replaced, through [`crate::ensure::ensure_sync`] (skipped when the
//! record already says the same; committed with the version it read). A version conflict (another writer got there
//! first) is read again and retried, never dropped in silence; a step the stored plan does not name (a fix pass's
//! own step) is not the record's to keep. What could not be saved becomes a warning on the run.

use harness_store::StoreError;
use serde_json::Value;

use super::StepExecutor;
use crate::ensure::{EnsureError, ensure_sync};
use crate::record::RunRecord;

/// How often a save that lost a version race is read again and retried.
const RETRIES: usize = 4;

fn stored_step<'r>(record: &'r RunRecord, step_id: &str) -> Option<&'r Value> {
    record
        .plan
        .as_ref()
        .and_then(|p| p.get("steps"))
        .and_then(Value::as_array)?
        .iter()
        .find(|s| s.get("step_id").and_then(Value::as_str) == Some(step_id))
}

impl StepExecutor<'_> {
    /// Writes the plan's step `index`, as it is in memory now, into the run's stored record.
    pub(crate) fn persist_step(&self, index: usize) {
        let step = self.step(index);
        let Ok(want) = serde_json::to_value(&step) else { return };
        for _ in 0..RETRIES {
            let outcome = ensure_sync(
                self.runs,
                None,
                &self.run_id,
                &step.step_id,
                None,
                |r| stored_step(r, &step.step_id) == Some(&want),
                |r| if stored_step(r, &step.step_id).is_some() { Ok(()) } else { Err("the stored plan does not name this step".into()) },
                |r| {
                    let steps = r.plan.as_mut().and_then(|p| p.get_mut("steps")).and_then(Value::as_array_mut).ok_or("no stored plan")?;
                    let slot = steps.iter_mut().find(|s| s.get("step_id").and_then(Value::as_str) == Some(step.step_id.as_str())).ok_or("no such step")?;
                    *slot = want.clone();
                    r.updated = super::unix_now();
                    Ok(())
                },
            );
            match outcome {
                Ok(_) | Err(EnsureError::NotFound(_) | EnsureError::PreconditionFailed { .. }) => return,
                Err(EnsureError::Store(StoreError::Conflict(_))) => continue,
                Err(other) => {
                    self.warn(format!("step {} could not be saved to the run's record ({other}); a crash now would run it again", step.step_id));
                    return;
                }
            }
        }
        self.warn(format!("step {} could not be saved to the run's record: it kept changing under the save", step.step_id));
    }

    pub(crate) fn warn(&self, text: String) {
        self.out(|o| {
            if !o.warnings.contains(&text) {
                o.warnings.push(text);
            }
        });
    }
}
