//! The one shared atomic write lives in `harness-store`; re-exported here for the callers that already import it.

pub use harness_store::fsio::write_atomic;
