//! Engagement surveys through Forms (S11-C4, package `hr_forms`): a cycle sends a published, anonymous form to every
//! active employee of a company (or one department), once, through Forms' own operation (`forms.form.send_survey`, HR's
//! granted use, `gate.rs`), and reads the results by department through `forms.form.results`, where a group under the
//! form's minimum is not shown. HR sends Forms an address and the employee's department (and branch, where the form groups
//! by location) and nothing else; it keeps no list of who was asked and no answer: only how many.

use async_trait::async_trait;
use ferrum_domain::util::{find, id, s, sys};
use ferrum_kernel::{Doc, DocHook, Error, Filter, HookCtx, HookRegistry, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

/// The package that brings the entity; its hook exists only where it is installed.
const PACKAGE: &str = "hr_forms";
const ENTITY: &str = "EngagementCycle";
/// The most employees one cycle sends to in one transaction.
const MOST: usize = 5000;

pub(crate) fn register(h: &mut HookRegistry) {
    h.scoped(&[PACKAGE.to_string()], |h| {
        h.register(ENTITY, Arc::new(EngagementHook));
    });
}

struct EngagementHook;

/// The form's group keys (`group_fields`: an anonymous survey's groups), as Forms keeps them: comma separated.
fn group_keys(form: &Doc) -> Vec<String> {
    s(form, "group_fields").unwrap_or_default().split(',').map(|k| k.trim().to_lowercase()).filter(|k| !k.is_empty()).collect()
}

/// A record's name field, read as the system (`None` when unset or gone).
async fn name_of(hc: &mut HookCtx<'_>, entity: &str, record: Option<Uuid>, field: &str, names: &mut HashMap<Uuid, String>) -> Result<Option<String>> {
    let Some(record) = record else { return Ok(None) };
    if let Some(n) = names.get(&record) {
        return Ok(Some(n.clone()));
    }
    let Some(found) = crate::lookup(hc, entity, Some(record)).await? else { return Ok(None) };
    let n = s(&found, field).unwrap_or_default().to_string();
    names.insert(record, n.clone());
    Ok(Some(n))
}

impl EngagementHook {
    async fn send(&self, hc: &mut HookCtx<'_>, me: Uuid) -> Result<Value> {
        let sctx = sys(hc.ctx);
        // 1. Under the cycle's row lock: sent once.
        let cycle = hc.kernel.get_tx(&sctx, hc.tx, ENTITY, me, true).await?;
        if s(&cycle, "status") != Some("Draft") {
            return Err(Error::invalid("this cycle was sent already"));
        }
        // 2. The form, as the caller reads it: published, anonymous, grouped by department.
        let form_id = id(&cycle, "form").ok_or_else(|| Error::field("form", "is required"))?;
        let form = hc.kernel.get_tx(hc.ctx, hc.tx, "Form", form_id, false).await?;
        if s(&form, "status") != Some("Published") {
            return Err(Error::field("form", "publish the form first"));
        }
        if form.get("anonymous").and_then(Value::as_bool) != Some(true) {
            return Err(Error::field("form", "an engagement survey is anonymous: tick Anonymous on the form"));
        }
        let keys = group_keys(&form);
        if !keys.iter().any(|k| k == "department") {
            return Err(Error::field("form", "add department to the form's group fields, so results can be read by department"));
        }
        let by_location = keys.iter().any(|k| k == "location");
        // 3. The audience, as the system.
        let mut filters = vec![Filter::eq("status", "Active"), Filter::eq("company", id(&cycle, "company").unwrap_or_default().to_string())];
        if let Some(dept) = id(&cycle, "department") {
            filters.push(Filter::eq("department", dept.to_string()));
        }
        // ponytail: 5000 calls in one transaction; a job in pages when a company is larger
        let people = find(hc.kernel, &sctx, hc.tx, "Employee", filters, Some("id asc"), (MOST + 1) as u32).await?;
        if people.len() > MOST {
            return Err(Error::invalid("more than 5000 employees: send it one department at a time"));
        }
        // 4. One invitation each, keyed by cycle and employee; nothing about the person but an address and their groups.
        let (mut invited, mut already, mut cooling, mut without) = (0i64, 0i64, 0i64, 0i64);
        let mut names = HashMap::new();
        for e in &people {
            let Some(address) = ["company_email", "user", "personal_email"].iter().find_map(|f| s(e, f).filter(|v| !v.is_empty())).map(str::to_string) else {
                without += 1;
                continue;
            };
            let mut groups = serde_json::Map::new();
            groups.insert("department".into(), json!(name_of(hc, "Department", id(e, "department"), "department_name", &mut names).await?.unwrap_or_default()));
            if by_location {
                groups.insert("location".into(), json!(name_of(hc, "Branch", id(e, "branch"), "branch_name", &mut names).await?.unwrap_or_default()));
            }
            let params = json!({"event_key": format!("engagement:{me}"), "recipient_email": address, "delivery": "Email",
                                "attributes": Value::Object(groups).to_string()});
            let key = format!("engagement:{me}:{}", id(e, "id").unwrap_or_default());
            let out = crate::gate::call(
                hc.kernel,
                hc.ctx,
                hc.tx,
                "forms.form.send_survey",
                json!({"id": form_id.to_string(), "params": params}),
                Some(key),
                "Sending the survey",
            )
            .await?;
            match out.get("status").and_then(Value::as_str) {
                Some("Sent" | "Scheduled") => invited += 1,
                Some("Already") => already += 1,
                Some("Cooling") => cooling += 1,
                _ => {}
            }
        }
        // 5. The cycle says it was sent and to how many; nothing per employee.
        let mut v = Doc::new();
        v.insert("status".into(), json!("Sent"));
        v.insert("invited".into(), json!(invited));
        v.insert("sent_on".into(), json!(chrono::Utc::now().to_rfc3339()));
        hc.kernel.set_values_tx(&sctx, hc.tx, ENTITY, me, v).await?;
        Ok(json!({"invited": invited, "already": already, "cooling": cooling, "without_address": without}))
    }

    /// Forms' results, as the caller may read them there: everyone's, or one department's.
    async fn results(&self, hc: &mut HookCtx<'_>, cycle: &Doc, params: &Value) -> Result<Value> {
        let form = id(cycle, "form").ok_or_else(|| Error::field("form", "is required"))?;
        let mut asked = json!({});
        let dept = params.get("department").and_then(Value::as_str).filter(|v| !v.is_empty()).and_then(|v| v.parse::<Uuid>().ok());
        if let Some(dept) = dept {
            let name = name_of(hc, "Department", Some(dept), "department_name", &mut HashMap::new())
                .await?
                .ok_or_else(|| Error::field("department", "no department has this id"))?;
            asked["filter"] = json!(json!([{"key": "department", "op": "eq", "value": name}]).to_string());
        }
        let out =
            crate::gate::call(hc.kernel, hc.ctx, hc.tx, "forms.form.results", json!({"id": form.to_string(), "params": asked}), None, "Reading the results")
                .await?;
        Ok(json!({"responses": out.get("responses").cloned().unwrap_or(Value::Null), "suppressed": out.get("suppressed").cloned().unwrap_or(json!(false)),
                  "questions": out.get("questions").cloned().unwrap_or(json!([]))}))
    }

    async fn close(&self, hc: &mut HookCtx<'_>, me: Uuid) -> Result<Value> {
        let sctx = sys(hc.ctx);
        let cycle = hc.kernel.get_tx(&sctx, hc.tx, ENTITY, me, true).await?;
        if s(&cycle, "status") != Some("Sent") {
            return Err(Error::invalid("only a cycle that was sent is closed"));
        }
        let mut v = Doc::new();
        v.insert("status".into(), json!("Closed"));
        hc.kernel.set_values_tx(&sctx, hc.tx, ENTITY, me, v).await?;
        Ok(json!({"status": "Closed"}))
    }
}

#[async_trait]
impl DocHook for EngagementHook {
    /// A cycle that was sent keeps its form and audience.
    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let Some(old) = crate::stored(hc, doc).await? else { return Ok(()) };
        if s(&old, "status") != Some("Draft") && ["form", "company", "department"].iter().any(|f| id(doc, f) != id(&old, f)) {
            return Err(Error::field("form", "A cycle that was sent keeps its form and audience"));
        }
        Ok(())
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        let me = id(doc, "id").ok_or_else(|| Error::internal("cycle without id"))?;
        match name {
            "send" => self.send(hc, me).await.map(Some),
            "results" => self.results(hc, doc, params).await.map(Some),
            "close" => self.close(hc, me).await.map(Some),
            _ => Ok(None),
        }
    }
}
