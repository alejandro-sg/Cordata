//! Run and step observation contracts (`Observer` trait and fanout helpers, harness RFC M6c).
//!
//! Observers receive worker prompts, streaming worker events, task results, and run-level events
//! without coupling the L2 orchestrator kernel to any concrete persistence or telemetry backend.

use std::sync::Arc;

use harness_protocol::RunEventKind;
use serde_json::Value;

use crate::types::Role;

/// Events emitted by the orchestrator kernel and step executor to registered [`Observer`]s.
#[derive(Debug, Clone)]
pub enum ObserveEvent<'a> {
    /// A worker call is starting with a task packet.
    TaskPrompt {
        run_id: &'a str,
        step_id: &'a str,
        attempt: usize,
        task_id: &'a str,
        role: Role,
        model: Option<&'a str>,
        prompt: &'a str,
    },
    /// A worker emitted a streaming event (or a person mid-run interaction such as `user_say`).
    WorkerEvent {
        run_id: &'a str,
        step_id: &'a str,
        attempt: usize,
        event_type: &'a str,
        payload: &'a Value,
    },
    /// A worker call finished with a result.
    TaskResult {
        run_id: &'a str,
        step_id: &'a str,
        attempt: usize,
        status: &'a str,
        result: &'a Value,
    },
    /// A run-level event (`RunEvent::to_value(kind, run_id, payload)`).
    RunEvent {
        kind: RunEventKind,
        run_id: &'a str,
        event: &'a Value,
    },
}

/// Watches orchestrator execution (step tapes, metrics, live event feeds).
pub trait Observer: Send + Sync {
    fn on(&self, event: &ObserveEvent<'_>);
}

/// No-op observer for tests or headless runs without observation.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopObserver;

impl Observer for NoopObserver {
    fn on(&self, _event: &ObserveEvent<'_>) {}
}

/// Fans each [`ObserveEvent`] out to an ordered list of observers.
#[derive(Default, Clone)]
pub struct FanoutObserver {
    observers: Vec<Arc<dyn Observer>>,
}

impl FanoutObserver {
    pub fn new(observers: Vec<Arc<dyn Observer>>) -> Self {
        Self { observers }
    }

    pub fn push(&mut self, observer: Arc<dyn Observer>) {
        self.observers.push(observer);
    }

    pub fn is_empty(&self) -> bool {
        self.observers.is_empty()
    }
}

impl Observer for FanoutObserver {
    fn on(&self, event: &ObserveEvent<'_>) {
        for observer in &self.observers {
            observer.on(event);
        }
    }
}
