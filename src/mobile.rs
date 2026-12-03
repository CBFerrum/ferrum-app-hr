//! A new hire's mobile number, checked (HR-MOBILE, package `hr_telecom`): Verify Mobile asks Telecom to look the number up;
//! when Telecom says it is a mobile (or cannot tell) a one-time code goes to it; Enter the Code makes one attempt with
//! Telecom; Telecom's approval, heard by the sink below and checked against the verification itself, marks the employee
//! Verified, once. Every call is Telecom's own operation through HR's granted use (`gate.rs`, or `call_tx` as the system
//! in the sink); a simulated approval in a workspace that is not a sandbox marks nothing. A changed number is unverified.

use async_trait::async_trait;
use ferrum_domain::util::{id, s, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::outbox::Event;
use ferrum_kernel::{Ctx, Doc, Error, EventSink, Filter, HookCtx, Kernel, Result};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// The package that adds the fields, the actions and the sink; nothing of this runs where it is not installed.
pub(crate) const PACKAGE: &str = "hr_telecom";
const CHECKING: &str = "Checking";
const CODE_SENT: &str = "Code Sent";
/// The fields a check writes, cleared when the number changes.
const FIELDS: [&str; 5] = ["hrt_mobile_state", "hrt_mobile_verified_at", "hrt_mobile_checked", "hrt_lookup", "hrt_verification"];

pub(crate) fn installed(hc: &HookCtx<'_>) -> bool {
    hc.ctx.schema.packages.iter().any(|p| p == PACKAGE)
}

/// What a verification proves for this employee (Telecom's `purpose`).
fn purpose(employee: Uuid) -> String {
    format!("hr.mobile:{employee}")
}

async fn set(hc: &mut HookCtx<'_>, employee: Uuid, values: Value) -> Result<()> {
    hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "Employee", employee, values.as_object().cloned().unwrap_or_default()).await
}

/// `verify_mobile`: the number looked up; an invalid one says so at once and gets no code.
pub(crate) async fn verify(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<Value> {
    let me = id(doc, "id").ok_or_else(|| Error::internal("employee without id"))?;
    let emp = hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "Employee", me, true).await?;
    let number =
        s(&emp, "cell_number").filter(|n| !n.trim().is_empty()).ok_or_else(|| Error::field("cell_number", "the employee has no mobile number"))?.to_string();
    let digest = format!("{:x}", Sha256::digest(number.as_bytes()));
    let key = format!("mobile-lookup:{me}:{}:{}", &digest[..16], s(&emp, "hrt_lookup").unwrap_or("first"));
    let made = crate::gate::call(
        hc.kernel,
        hc.ctx,
        hc.tx,
        "telecom.telecom_lookup.create",
        json!({"values": {"phone_number": number, "want_line_type": true}}),
        Some(key),
        "Checking the number",
    )
    .await?;
    if made.get("valid").and_then(Value::as_bool) == Some(false) {
        set(hc, me, json!({"hrt_mobile_state": "Not a Mobile"})).await?;
        return Ok(json!({"state": "Not a Mobile"}));
    }
    let lookup = made.get("id").cloned().unwrap_or(Value::Null);
    set(
        hc,
        me,
        json!({"hrt_lookup": lookup, "hrt_mobile_checked": number, "hrt_mobile_state": CHECKING, "hrt_verification": null, "hrt_mobile_verified_at": null}),
    )
    .await?;
    Ok(json!({"state": CHECKING}))
}

/// `confirm_mobile`: one attempt at the code, as Telecom answers it. The marking is the sink's alone.
pub(crate) async fn confirm(hc: &mut HookCtx<'_>, doc: &Doc, params: &Value) -> Result<Value> {
    let verification =
        s(doc, "hrt_verification").filter(|v| !v.is_empty()).ok_or_else(|| Error::invalid("no code was sent: press Verify Mobile first"))?.to_string();
    let code = params.get("code").and_then(Value::as_str).map(str::trim).filter(|c| !c.is_empty()).ok_or_else(|| Error::field("code", "is required"))?;
    // Each attempt is its own effect; Telecom caps them at five.
    let key = format!("mobile-check:{verification}:{}", Uuid::now_v7());
    let out = crate::gate::call(
        hc.kernel,
        hc.ctx,
        hc.tx,
        "telecom.telecom_verification.check",
        json!({"id": verification, "params": {"code": code}}),
        Some(key),
        "Checking the code",
    )
    .await?;
    Ok(json!({"approved": out.get("approved").cloned().unwrap_or(json!(false)), "state": out.get("state").cloned().unwrap_or(Value::Null)}))
}

/// Before an employee is saved where the package is installed: a changed number is unverified.
pub(crate) async fn number_changed(hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
    let Some(old) = crate::stored(hc, doc).await? else { return Ok(()) };
    if s(&old, "hrt_mobile_state").is_none() || !doc.contains_key("cell_number") || s(doc, "cell_number") == s(&old, "cell_number") {
        return Ok(());
    }
    for f in FIELDS {
        doc.insert(f.into(), Value::Null);
    }
    Ok(())
}

/// Hears Telecom: a finished lookup sends the code to a mobile; an approved verification marks the employee, once.
pub struct MobileEvents;

impl MobileEvents {
    /// The employee whose field `field` names `value` and whose check is at `state`, locked; none when it moved on.
    async fn waiting(k: &Kernel, ctx: &Ctx, tx: &mut ferrum_kernel::Tx, field: &str, value: &str, state: &str) -> Result<Option<Doc>> {
        let found = k.find_tx(ctx, tx, "Employee", &[Filter::eq(field, value), Filter::eq("hrt_mobile_state", state)], None, 1).await?;
        let Some(e) = found.first().and_then(|e| id(e, "id")) else { return Ok(None) };
        let locked = k.get_tx(ctx, tx, "Employee", e, true).await?;
        Ok((s(&locked, field) == Some(value) && s(&locked, "hrt_mobile_state") == Some(state)).then_some(locked))
    }
}

#[async_trait]
impl EventSink for MobileEvents {
    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        if !matches!(ev.topic.as_str(), "telecom.lookup_done" | "telecom.verification_status") {
            return Ok(());
        }
        // A simulated result in a workspace that is not a sandbox marks nothing.
        if ev.payload["simulated"].as_bool() == Some(true) && ev.payload["sandbox"].as_bool() != Some(true) {
            return Ok(());
        }
        let schema = k.registry.schema(ev.tenant_id).await?;
        if !schema.packages.iter().any(|p| p == PACKAGE) {
            return Ok(());
        }
        let ctx = Ctx::system(ev.tenant_id, schema);
        let mut tx = k.db.system_tenant_tx(ev.tenant_id).await?;
        let handle = crate::keys::handle(k)?;
        if ev.topic == "telecom.lookup_done" {
            let Some(lookup) = ev.payload["lookup"].as_str() else { return Ok(()) };
            let Some(emp) = Self::waiting(k, &ctx, &mut tx, "hrt_lookup", lookup, CHECKING).await? else { return Ok(()) };
            let me = id(&emp, "id").unwrap_or_default();
            let mobile = ev.payload["state"] == "Done" && matches!(ev.payload["line_type"].as_str(), Some("Mobile" | "Unknown"));
            let values = if !mobile {
                json!({"hrt_mobile_state": "Not a Mobile"})
            } else {
                let ask = Invocation::new(
                    "telecom.telecom_verification.create",
                    json!({"values": {"to_address": s(&emp, "hrt_mobile_checked"), "channel": "sms", "purpose": purpose(me), "client_ref": me.to_string()}}),
                )
                .key(format!("mobile-code:{me}:{lookup}"));
                let made = k.call_tx(&handle, &ctx, &mut tx, &ask).await?.result;
                json!({"hrt_verification": made.get("id").cloned().unwrap_or(Value::Null), "hrt_mobile_state": CODE_SENT})
            };
            k.set_values_tx(&ctx, &mut tx, "Employee", me, values.as_object().cloned().unwrap_or_default()).await?;
        } else {
            let Some(verification) = ev.payload["verification"].as_str() else { return Ok(()) };
            // Only the verification this employee waits on, at Code Sent: a repeat finds it moved on.
            let Some(emp) = Self::waiting(k, &ctx, &mut tx, "hrt_verification", verification, CODE_SENT).await? else { return Ok(()) };
            let me = id(&emp, "id").unwrap_or_default();
            let state = match ev.payload["state"].as_str() {
                Some("Approved") => {
                    // Checked against the verification itself, not the event.
                    let read = Invocation::new("telecom.telecom_verification.read", json!({"id": verification}));
                    let v = k.call_tx(&handle, &ctx, &mut tx, &read).await?.result;
                    let same = v["purpose"].as_str() == Some(purpose(me).as_str())
                        && v["state"] == "Approved"
                        && s(&emp, "cell_number").is_some()
                        && s(&emp, "cell_number") == s(&emp, "hrt_mobile_checked");
                    if same { "Verified" } else { "Failed" }
                }
                Some("Canceled" | "Expired" | "Max Attempts Reached" | "Failed") => "Failed",
                _ => return Ok(()),
            };
            let mut values = json!({"hrt_mobile_state": state});
            if state == "Verified" {
                values["hrt_mobile_verified_at"] = ev.payload["at"].clone();
            }
            k.set_values_tx(&ctx, &mut tx, "Employee", me, values.as_object().cloned().unwrap_or_default()).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
