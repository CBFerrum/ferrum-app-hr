//! An offer letter and a new hire's document pack sent for signature through Sign (package `hr_sign`). The offer's
//! button makes the offer letter's PDF (`hr.offer_letter`; its SHA-256 goes to Sign so that what is signed is what was
//! made), the onboarding's sends the one PDF pack HR attached; each asks Sign for a request about the record through
//! Sign's own operation at the gate (HR's handle, `gate.rs`), in this transaction, once per request. What Sign says when
//! the request ends (its events `sign.request_*`) is heard by the sink below: signed, the sealed PDF is copied onto the
//! record and an offer still awaiting its answer is accepted; declined, expired, voided or failed, the record says so and
//! may be sent again. Only the request the record waits on is heard, once.

use async_trait::async_trait;
use ferrum_domain::util::{id, s, sys};
use ferrum_kernel::documents::{Generate, generate};
use ferrum_kernel::outbox::Event;
use ferrum_kernel::{Ctx, Doc, Error, EventSink, HookCtx, Kernel, Result};
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// The package that gives the offer and the onboarding their buttons; the sink and the actions exist only where it is.
pub(crate) const PACKAGE: &str = "hr_sign";
/// Sign's operation for a request about a record (the `uses` of the package `hr_sign`).
const CREATE: &str = "sign.sign_request.create";
/// What the record says while the request is out.
const OUT: &str = "Out for Signature";

/// HR Managers and HR Users send for signature (the action's `permission` says which records); nobody else.
fn hr_only(hc: &HookCtx<'_>) -> Result<()> {
    if hc.ctx.is_system || hc.ctx.is_admin || hc.ctx.has_role("HR Manager") || hc.ctx.has_role("HR User") {
        return Ok(());
    }
    Err(Error::Forbidden("only HR sends documents for signature".into()))
}

/// Whether `hr_sign` is installed in the caller's workspace.
pub(crate) fn installed(hc: &HookCtx<'_>) -> bool {
    hc.ctx.schema.packages.iter().any(|p| p == PACKAGE)
}

fn given(params: &Value) -> Option<String> {
    params.get("to").and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string)
}

/// One request to Sign, then the record (`entity` `record`) says it is out.
async fn ask(hc: &mut HookCtx<'_>, entity: &str, record: Uuid, values: Value, key: String) -> Result<Value> {
    let made = crate::gate::call(hc.kernel, hc.ctx, hc.tx, CREATE, json!({"values": values}), Some(key), "Sending for signature").await?;
    let request =
        made.get("id").and_then(Value::as_str).and_then(|v| v.parse::<Uuid>().ok()).ok_or_else(|| Error::internal("Sign made a request without an id"))?;
    let mut v = Doc::new();
    v.insert("hrs_sign_request".into(), json!(request.to_string()));
    v.insert("hrs_signature_status".into(), json!(OUT));
    v.insert("hrs_signature_note".into(), Value::Null);
    hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, entity, record, v).await?;
    Ok(json!({"sign_request": request.to_string(), "signature_status": OUT}))
}

/// The action `send_for_signature` of a submitted JobOffer: the offer letter to the applicant.
pub(crate) async fn send_offer(hc: &mut HookCtx<'_>, offer: &Doc, params: &Value) -> Result<Value> {
    hr_only(hc)?;
    let oid = id(offer, "id").ok_or_else(|| Error::internal("offer without id"))?;
    // Sign signs PDFs, and the file made here cannot be read back until this commits, so it is checked now what it will be.
    if !hc.kernel.pdf_enabled() {
        return Err(Error::invalid("Sign signs PDFs, and this server has no PDF service (FERRUM_PDF_URL): set it up, or issue the offer letter as it is"));
    }
    let email = given(params)
        .or_else(|| s(offer, "applicant_email").filter(|e| !e.is_empty()).map(str::to_string))
        .ok_or_else(|| Error::invalid("there is no address to send it to: give one, or give the applicant an e-mail address"))?;
    let number = s(offer, "number").unwrap_or_default().to_string();
    let name = s(offer, "applicant_name").unwrap_or_default().to_string();
    let mut values = Map::new();
    values.insert("serial".into(), json!(number));
    let made = generate(
        hc.kernel,
        hc.tx,
        hc.ctx,
        &Generate { template: "hr.offer_letter".into(), record: oid, name: Some(format!("Offer letter {name}")), values, ..Default::default() },
    )
    .await?;
    let company = match id(offer, "company") {
        Some(c) => hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "Company", c, false).await.ok().and_then(|co| s(&co, "company_name").map(str::to_string)),
        None => None,
    }
    .unwrap_or_default();
    let values = json!({
        "title": format!("Offer letter {number}"),
        "message": format!("Please sign your offer from {company}"),
        "document": made.url,
        "source_sha256": made.sha256,
        "signers": [{"role": "Candidate", "name": name, "email": email, "signing_order": 1}],
        "reference_entity": "JobOffer",
        "reference_id": oid.to_string(),
        "send_on_create": true,
        "verify_identity": "Email Code",
    });
    // One request per request before it: a new one after the last ended names it.
    let key = format!("offer-sign:{oid}:{}", s(offer, "hrs_sign_request").unwrap_or("first"));
    ask(hc, "JobOffer", oid, values, key).await
}

/// The action `send_pack_for_signature` of an EmployeeOnboarding: the pack HR attached, to the new hire.
pub(crate) async fn send_pack(hc: &mut HookCtx<'_>, onboarding: &Doc, params: &Value) -> Result<Value> {
    hr_only(hc)?;
    let bid = id(onboarding, "id").ok_or_else(|| Error::internal("onboarding without id"))?;
    let pack = s(onboarding, "hrs_pack").filter(|p| !p.is_empty()).ok_or_else(|| Error::field("hrs_pack", "attach the documents to sign first"))?.to_string();
    let email = match given(params) {
        Some(e) => Some(e),
        None => hire_address(hc, onboarding).await?,
    }
    .ok_or_else(|| Error::invalid("there is no address to send it to: give one, or give the new hire an e-mail address"))?;
    let name = s(onboarding, "employee_name").unwrap_or_default().to_string();
    let values = json!({
        "title": format!("Documents for {name}"),
        "message": format!("Please sign your documents, {name}"),
        "document": pack,
        "signers": [{"role": "New hire", "name": name, "email": email, "signing_order": 1}],
        "reference_entity": "EmployeeOnboarding",
        "reference_id": bid.to_string(),
        "send_on_create": true,
        "verify_identity": "Email Code",
    });
    let key = format!("onboarding-sign:{bid}:{}", s(onboarding, "hrs_sign_request").unwrap_or("first"));
    ask(hc, "EmployeeOnboarding", bid, values, key).await
}

/// The new hire's address: the linked offer's applicant's, else the applicant's, else the employee's personal one.
async fn hire_address(hc: &mut HookCtx<'_>, onboarding: &Doc) -> Result<Option<String>> {
    for (entity, link, field) in
        [("JobOffer", "job_offer", "applicant_email"), ("JobApplicant", "job_applicant", "email_id"), ("Employee", "employee", "personal_email")]
    {
        if let Some(found) = crate::lookup(hc, entity, id(onboarding, link)).await?
            && let Some(email) = s(&found, field).filter(|e| !e.is_empty())
        {
            return Ok(Some(email.to_string()));
        }
    }
    Ok(None)
}

/// Hears Sign's events about a request made for a JobOffer or an EmployeeOnboarding.
pub struct SignEvents;

#[async_trait]
impl EventSink for SignEvents {
    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        let (state, said) = match ev.topic.as_str() {
            "sign.request_completed" => ("Signed", None),
            "sign.request_declined" => ("Declined", Some("declined to sign")),
            "sign.request_expired" => ("Expired", Some("The request expired before {who} signed")),
            "sign.request_voided" => ("Voided", Some("The request was voided")),
            "sign.request_failed" => ("Failed", Some("The request could not be sent")),
            _ => return Ok(()),
        };
        let (entity, who, signed_field) = match ev.payload["reference_entity"].as_str() {
            Some("JobOffer") => ("JobOffer", "The applicant", "hrs_signed_offer"),
            Some("EmployeeOnboarding") => ("EmployeeOnboarding", "The new hire", "hrs_signed_pack"),
            _ => return Ok(()),
        };
        let (Some(request), Some(record)) = (ev.record_id, ev.payload["reference_id"].as_str().and_then(|v| v.parse::<Uuid>().ok())) else {
            return Ok(());
        };
        let ctx = Ctx::system(ev.tenant_id, k.registry.schema(ev.tenant_id).await?);
        let mut tx = k.db.system_tenant_tx(ev.tenant_id).await?;
        let doc = match k.get_tx(&ctx, &mut tx, entity, record, true).await {
            Ok(d) => d,
            Err(Error::NotFound(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        // Only the request this record waits on, and once: a repeat of the event, or one of an earlier request, finds it moved on.
        if s(&doc, "hrs_sign_request") != Some(request.to_string().as_str()) || s(&doc, "hrs_signature_status") != Some(OUT) {
            return Ok(());
        }
        let mut v = Doc::new();
        v.insert("hrs_signature_status".into(), json!(state));
        if let Some(said) = said {
            let said = if state == "Declined" { format!("{who} {said}") } else { said.replace("{who}", &who.to_lowercase()) };
            let note = match ev.payload["reason"].as_str().filter(|r| !r.is_empty()) {
                Some(why) => format!("{said}: {why}"),
                None => said,
            };
            v.insert("hrs_signature_note".into(), json!(note));
        }
        if state == "Signed" {
            // A copy of the sealed PDF of the record's own, which whoever reads the record may open.
            let sealed = ev.payload["sealed_document"].as_str().and_then(|u| u.rsplit('/').next()).and_then(|f| f.parse::<Uuid>().ok());
            if let Some(file) = sealed {
                let copy = k.copy_file(&ctx, file, Some((entity, record))).await?;
                v.insert(signed_field.into(), copy.get("url").cloned().unwrap_or(Value::Null));
            }
        }
        k.set_values_tx(&ctx, &mut tx, entity, record, v).await?;
        // Signed, an offer still awaiting its answer is accepted as the offer's own Accept does. One answered or cancelled
        // meanwhile keeps what it is: the signed PDF is on it, and a person decides.
        let awaiting = doc.get("docstatus").and_then(Value::as_i64) == Some(1) && s(&doc, "status") == Some("Awaiting Response");
        if state == "Signed" && entity == "JobOffer" && awaiting {
            let def = ctx.schema.entity(entity).ok_or_else(|| Error::internal("an offer event without the entity"))?;
            let mut hc = HookCtx { kernel: k, ctx: &ctx, tx: &mut tx, entity: def };
            crate::talent::OfferHook.decide(&mut hc, &doc, "Accepted").await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
