//! HR's handle on the vault (Ferrum docs/operations.md, "The vault"): what HR's calls to other apps' operations
//! (`gate.rs`) present, kept beside the site HR registered with it.

use ferrum_kernel::vault::Vault;
use ferrum_kernel::{Error, Kernel, Result, Site};
use std::sync::{Arc, Mutex};

/// Each registration's handle, by the site it registered: one process may hold kernels of several registries (a test's
/// side by side), and each kernel accepts only the handle its own registry gave.
static HANDLES: Mutex<Vec<(usize, Vault)>> = Mutex::new(Vec::new());

fn address(site: &Arc<dyn Site>) -> usize {
    Arc::as_ptr(site) as *const () as usize
}

/// Keeps the handle HR's registration was given, beside the site it registered with it.
pub(crate) fn remember(site: &Arc<dyn Site>, v: Vault) {
    HANDLES.lock().unwrap_or_else(|e| e.into_inner()).push((address(site), v));
}

pub(crate) fn handle(k: &Kernel) -> Result<Vault> {
    let missing = || Error::Unavailable("HR was registered without its vault handle: register it as the server does, hooks.app(\"hr\", …)".into());
    let at = address(k.hooks.site("hr").ok_or_else(missing)?);
    let held = HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    held.iter().rev().find(|(a, _)| *a == at).map(|(_, v)| v.clone()).ok_or_else(missing)
}
