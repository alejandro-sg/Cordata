//! Approval receipts (H-06): a person's "allow once" for one exact call, bound to the tool, a hash of its arguments
//! and a hash of the content it would write or run, durable and redeemable once. The store is
//! `harness_store::ReceiptStore`; this module computes the binding and is the only way to issue or redeem one.
//! (Policy `chat.allow` matches and auto-judge allows write audit records, never receipts.)

use harness_store::{Receipt, ReceiptStore, StoreError};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

fn hex(bytes: impl AsRef<[u8]>) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// `value` with every object's keys sorted, so the same arguments hash the same whatever order a model wrote them in.
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<_> = map.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), canonical(&map[k]))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

/// `(args_sha256, content_sha256)` for a call.
pub fn binding(args: &Value, content: &[u8]) -> (String, String) {
    (hex(canonical(args).to_string()), hex(content))
}

/// Issues receipt `id` for exactly this call.
pub fn issue(store: &dyn ReceiptStore, id: &str, tool: &str, args: &Value, content: &[u8], by: &str, now: f64) -> Result<Receipt, StoreError> {
    let (args_sha256, content_sha256) = binding(args, content);
    let receipt = Receipt { id: id.to_owned(), tool: tool.to_owned(), args_sha256, content_sha256, by: by.to_owned(), issued_at: now };
    store.put(&receipt)?;
    Ok(receipt)
}

/// Redeems receipt `id` for this call: once. A replay is `Conflict`; a receipt for another call (other tool, arguments
/// or content) is `Mismatch` and stays redeemable for the call it names.
pub fn redeem(store: &dyn ReceiptStore, id: &str, tool: &str, args: &Value, content: &[u8]) -> Result<Receipt, StoreError> {
    let (args_sha256, content_sha256) = binding(args, content);
    store.consume(id, tool, &args_sha256, &content_sha256)
}
