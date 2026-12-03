//! HR's postings to the company ledger, through ERP's operations (`accounting.company.post_entry` and
//! `.reverse_entries`, package `accounting` 0.4.4) and HR's granted use of them, never ERP's crate. Lines are sent as
//! they are made, in the company's currency; ERP merges those that share an account and dimensions and rounds each to
//! the currency (`merge: true`), as its ledger always did for HR.

use chrono::NaiveDate;
use ferrum_kernel::{Error, HookCtx, Result};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// One line: positive debits, negative credits, in the company's currency.
pub(crate) struct Line {
    account: Uuid,
    amount: Decimal,
    cost_center: Option<Uuid>,
    project: Option<Uuid>,
    against: Option<(String, Uuid)>,
    remarks: Option<String>,
}

impl Line {
    pub(crate) fn new(account: Uuid, amount: Decimal) -> Line {
        Line { account, amount, cost_center: None, project: None, against: None, remarks: None }
    }
    pub(crate) fn cost_center(mut self, c: Option<Uuid>) -> Line {
        self.cost_center = c;
        self
    }
    pub(crate) fn project(mut self, p: Option<Uuid>) -> Line {
        self.project = p;
        self
    }
    pub(crate) fn against(mut self, entity: &str, id: Uuid) -> Line {
        self.against = Some((entity.to_string(), id));
        self
    }
    pub(crate) fn remarks(mut self, r: impl Into<String>) -> Line {
        self.remarks = Some(r.into());
        self
    }

    /// The row `post_entry` takes; none for a zero amount.
    fn row(&self) -> Option<Value> {
        if self.amount.is_zero() {
            return None;
        }
        let mut r = Map::new();
        r.insert("account".into(), json!(self.account.to_string()));
        let (side, amount) = if self.amount > Decimal::ZERO { ("debit", self.amount) } else { ("credit", -self.amount) };
        r.insert(side.into(), json!(amount.normalize().to_string()));
        if let Some(c) = self.cost_center {
            r.insert("cost_center".into(), json!(c.to_string()));
        }
        if let Some(p) = self.project {
            r.insert("project".into(), json!(p.to_string()));
        }
        if let Some((entity, id)) = &self.against {
            r.insert("against_entity".into(), json!(entity));
            r.insert("against_id".into(), json!(id.to_string()));
        }
        if let Some(x) = &self.remarks {
            r.insert("remarks".into(), json!(x));
        }
        Some(Value::Object(r))
    }
}

/// One entry of a record of HR's (`source_entity`, `source_id`) in one company.
pub(crate) struct Entry {
    company: Uuid,
    on: NaiveDate,
    source: (String, Uuid),
    number: Option<String>,
    pub(crate) memo: Option<String>,
    pub(crate) lines: Vec<Line>,
}

impl Entry {
    pub(crate) fn new(company: Uuid, on: NaiveDate, source_entity: &str, source_id: Uuid, number: Option<String>) -> Entry {
        Entry { company, on, source: (source_entity.to_string(), source_id), number, memo: None, lines: Vec::new() }
    }
}

/// Posts `entry` once per `key` (a repeat of the key answers the first posting and posts nothing): the entry's id, none
/// when there was nothing to post or every line netted to nothing.
pub(crate) async fn post(hc: &mut HookCtx<'_>, entry: Entry, key: String) -> Result<Option<Uuid>> {
    let rows: Vec<Value> = entry.lines.iter().filter_map(Line::row).collect();
    if rows.is_empty() {
        return Ok(None);
    }
    let params = json!({
        "posting_date": entry.on.to_string(),
        "source_entity": entry.source.0,
        "source_id": entry.source.1.to_string(),
        "source_number": entry.number,
        "memo": entry.memo,
        "merge": true,
        "lines": serde_json::to_string(&rows).map_err(|e| Error::internal(e.to_string()))?,
    });
    let input = json!({"id": entry.company.to_string(), "params": params});
    let out = crate::gate::call(hc.kernel, hc.ctx, hc.tx, "accounting.company.post_entry", input, Some(key), "Posting to the ledger").await?;
    Ok(out.get("entry").and_then(Value::as_str).and_then(|v| v.parse().ok()))
}

/// Reverses every entry posted for `entity` `id` and not yet reversed, each dated like its original (today where the
/// original's period is closed), once per `key`: how many were reversed.
pub(crate) async fn reverse(hc: &mut HookCtx<'_>, company: Uuid, entity: &str, id: Uuid, key: String) -> Result<usize> {
    let params = json!({"source_entity": entity, "source_id": id.to_string(), "on": hc.ctx.today().to_string(), "as_original": true});
    let input = json!({"id": company.to_string(), "params": params});
    let out = crate::gate::call(hc.kernel, hc.ctx, hc.tx, "accounting.company.reverse_entries", input, Some(key), "Reversing what was posted").await?;
    Ok(out.get("reversed").and_then(Value::as_u64).unwrap_or(0) as usize)
}
