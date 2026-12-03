//! HR's calls to other apps' operations, through the gate as HR for the caller's person, in the caller's transaction.

use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, Error, Kernel, Result, Tx};
use serde_json::Value;

/// Operation `capability` with `input`, once per `key` (none for a query). `what` names the feature for the person when
/// the operation is not there; every other refusal is the operation's own, unchanged.
pub(crate) async fn call(k: &Kernel, ctx: &Ctx, tx: &mut Tx, capability: &str, input: Value, key: Option<String>, what: &str) -> Result<Value> {
    let mut inv = Invocation::new(capability, input);
    if let Some(key) = key {
        inv = inv.key(key);
    }
    k.call_tx(&crate::keys::handle(k)?, ctx, tx, &inv).await.map(|done| done.result).map_err(|e| {
        if e.code() == "capability_unavailable" {
            Error::invalid(format!("{what} needs {capability}, which is not installed here (install or update its app): {e}"))
        } else {
            e
        }
    })
}
