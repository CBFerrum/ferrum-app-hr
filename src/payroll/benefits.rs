//! Benefits (hr-8): plans with a coverage period, who may enrol and when, dependants, and the employee's and the
//! employer's contributions taken through payroll as repeating additional salaries, each made once per enrolment.
//! Nothing here takes money from pay by itself: the additional salaries do, under payroll's own rules (nothing added
//! to a period already paid, a paid one stopped rather than cancelled).

use super::{paid_through, stop_or_change};
use crate::{employee_of, full_access, lookup, opt_date, stamp_company, stored};
use async_trait::async_trait;
use chrono::{Duration, NaiveDate};
use ferrum_domain::util::{d, elevated, id, money, rows, s, set, sys};
use ferrum_kernel::{Action, Doc, DocHook, Error, FieldError, HookCtx, Result};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::HashSet;
use uuid::Uuid;

/// A plan's terms an enrolment takes: fixed while a live enrolment names the plan.
const TERMS: &[&str] = &[
    "company",
    "coverage_from",
    "coverage_to",
    "employee_contribution",
    "employer_contribution",
    "dependant_contribution",
    "deduction_component",
    "employer_component",
];

pub(crate) struct PlanHook;

#[async_trait]
impl DocHook for PlanHook {
    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let mut errors = Vec::new();
        for (field, kind) in [("deduction_component", "Deduction"), ("employer_component", "Employer Contribution")] {
            if let Some(c) = lookup(hc, "SalaryComponent", id(doc, field)).await?
                && s(&c, "component_type") != Some(kind)
            {
                errors.push(FieldError::new(field, format!("must be a component of type {kind}")));
            }
        }
        let mut seen = HashSet::new();
        for (i, r) in rows(doc, "eligible_types").iter().enumerate() {
            if !seen.insert(id(r, "employment_type")) {
                errors.push(FieldError::new("employment_type", "is listed twice").in_row("eligible_types", i));
            }
        }
        if let Some(old) = stored(hc, doc).await? {
            let live: bool = sqlx::query_scalar(
                "select exists(select 1 from e_benefit_enrolment where tenant_id = $1 and plan = $2 and (docstatus = 0 or (docstatus = 1 and status = 'Active')))",
            )
            .bind(hc.ctx.tenant)
            .bind(id(doc, "id"))
            .fetch_one(&mut **hc.tx)
            .await?;
            if live {
                for f in TERMS {
                    if !same(old.get(*f), doc.get(*f)) {
                        errors.push(FieldError::new(*f, "enrolments use this; make a new plan for new terms"));
                    }
                }
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(Error::Validation(errors)) }
    }
}

/// Two stored values alike: decimals by value (`500` and `500.00`), empty and null alike, the rest as JSON.
fn same(a: Option<&Value>, b: Option<&Value>) -> bool {
    let norm = |v: Option<&Value>| match v {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(t)) if t.is_empty() => Value::Null,
        Some(v) => ferrum_kernel::value::parse_decimal(v).map(|x| json!(x.normalize().to_string())).unwrap_or_else(|_| v.clone()),
    };
    norm(a) == norm(b)
}

/// The day the employee becomes eligible for the plan: joining plus the waiting period.
fn eligible_on(emp: &Doc, plan: &Doc) -> Option<NaiveDate> {
    let days = plan.get("waiting_period_days").and_then(Value::as_i64).unwrap_or(0).max(0);
    opt_date(emp, "date_of_joining").map(|j| j + Duration::days(days))
}

/// Whether an employee may enrol themselves in the plan today: their employment type, the waiting period, then the
/// enrolment days or the new joiner's days after becoming eligible.
fn may_enrol_self(emp: &Doc, plan: &Doc, today: NaiveDate) -> std::result::Result<(), String> {
    let types: Vec<Option<Uuid>> = rows(plan, "eligible_types").iter().map(|r| id(r, "employment_type")).collect();
    if !types.is_empty() && !types.contains(&id(emp, "employment_type")) {
        return Err("this plan is not for your employment type".into());
    }
    let Some(eligible) = eligible_on(emp, plan) else { return Err("your joining date is not set".into()) };
    if today < eligible {
        return Err(format!("you can enrol from {eligible}"));
    }
    let in_window = opt_date(plan, "enrolment_opens").is_none_or(|o| today >= o) && opt_date(plan, "enrolment_closes").is_none_or(|c| today <= c);
    let newcomer_days = plan.get("new_joiner_days").and_then(Value::as_i64).unwrap_or(30).max(0);
    if !(in_window || today <= eligible + Duration::days(newcomer_days)) {
        return Err("enrolment for this plan is closed".into());
    }
    Ok(())
}

pub(crate) struct EnrolmentHook;

impl EnrolmentHook {
    /// The enrolment's plan, or a refusal on `plan`.
    async fn plan(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<Doc> {
        lookup(hc, "BenefitPlan", id(doc, "plan")).await?.ok_or_else(|| Error::field("plan", "is required"))
    }

    /// One repeating additional salary of `component` for `amount` from `from` to the coverage's end, submitted.
    async fn make(hc: &mut HookCtx<'_>, doc: &Doc, component: Option<Uuid>, amount: Decimal, from: NaiveDate) -> Result<Uuid> {
        let component = component.ok_or_else(|| Error::invalid("the plan names no component for this contribution"))?;
        let number = s(doc, "number").unwrap_or_default().to_string();
        let mut a = Doc::new();
        set(&mut a, "employee", doc.get("employee").cloned().unwrap_or_default());
        set(&mut a, "salary_component", component.to_string());
        set(&mut a, "amount", money(amount));
        set(&mut a, "payroll_date", from.to_string());
        set(&mut a, "recurring", true);
        set(&mut a, "to_date", doc.get("coverage_to").cloned().unwrap_or_default());
        set(&mut a, "every", 1);
        set(&mut a, "reason", format!("Benefit enrolment {number}"));
        set(&mut a, "ref_doctype", "Benefit Enrolment");
        set(&mut a, "ref_docname", number);
        // The employee who enrols holds no right on additional salaries; the record still names them as its maker.
        let user = elevated(hc.ctx);
        let made = hc.kernel.insert_tx(&user, hc.tx, "AdditionalSalary", a).await?;
        let made = id(&made, "id").ok_or_else(|| Error::internal("additional salary without id"))?;
        hc.kernel.submit_tx(&user, hc.tx, "AdditionalSalary", made, None).await?;
        Ok(made)
    }

    /// Stops the enrolment's contributions with the last period paid: one never paid is cancelled, one already run out
    /// is left, the rest end with the last period paid (Stop or Change).
    async fn end(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<Value> {
        let emp = id(doc, "employee").ok_or_else(|| Error::field("employee", "is required"))?;
        hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "Employee", emp, true).await?;
        let me = id(doc, "id").ok_or_else(|| Error::internal("enrolment without id"))?;
        // Read again under the lock: a second End that waited finds it ended.
        let now = hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "BenefitEnrolment", me, true).await?;
        if s(&now, "status") != Some("Active") {
            return Err(Error::invalid("this enrolment is not active"));
        }
        let last_paid = paid_through(hc, Some(emp)).await?;
        for link in ["deduction", "employer_share"] {
            let Some(a) = id(&now, link) else { continue };
            let a = hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "AdditionalSalary", a, true).await?;
            if a.get("docstatus").and_then(Value::as_i64) != Some(1) {
                continue;
            }
            let first = opt_date(&a, "payroll_date");
            match last_paid {
                Some(p) if first.is_some_and(|f| p >= f) => {
                    if opt_date(&a, "to_date").is_none_or(|t| t > p) {
                        stop_or_change(hc, &a, &json!({})).await?;
                    }
                }
                _ => {
                    hc.kernel.cancel_tx(&sys(hc.ctx), hc.tx, "AdditionalSalary", id(&a, "id").unwrap_or_default(), None).await?;
                }
            }
        }
        let today = hc.ctx.today();
        let mut v = Doc::new();
        set(&mut v, "status", "Ended");
        set(&mut v, "ended_on", today.to_string());
        hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "BenefitEnrolment", me, v).await?;
        Ok(json!({"status": "Ended", "ended_on": today.to_string()}))
    }
}

#[async_trait]
impl DocHook for EnrolmentHook {
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        stamp_company(hc, doc).await?;
        let draft = doc.get("docstatus").and_then(Value::as_i64).unwrap_or(0) == 0;
        if let Some(plan) = lookup(hc, "BenefitPlan", id(doc, "plan")).await? {
            set(doc, "coverage_to", plan.get("coverage_to").cloned().unwrap_or_default());
            if opt_date(doc, "coverage_from").is_none()
                && let Some(from) = opt_date(&plan, "coverage_from")
            {
                set(doc, "coverage_from", from.max(hc.ctx.today()).to_string());
            }
            if draft {
                let n = Decimal::from(rows(doc, "dependants").len() as u64);
                set(doc, "employee_contribution", money(d(&plan, "employee_contribution") + n * d(&plan, "dependant_contribution")));
                set(doc, "employer_contribution", money(d(&plan, "employer_contribution")));
            }
        }
        // What payroll was given and where it stands are the server's, never the caller's.
        let old = stored(hc, doc).await?;
        for f in ["status", "deduction", "employer_share", "ended_on"] {
            set(doc, f, old.as_ref().and_then(|o| o.get(f).cloned()).unwrap_or_default());
        }
        if old.is_none() {
            set(doc, "status", "Draft");
        }
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if doc.get("docstatus").and_then(Value::as_i64).unwrap_or(0) != 0 {
            return Ok(());
        }
        let plan = Self::plan(hc, doc).await?;
        if id(&plan, "company") != id(doc, "company") {
            return Err(Error::field("plan", "belongs to another company"));
        }
        let mut errors = Vec::new();
        if let (Some(from), Some(p_from), Some(p_to)) = (opt_date(doc, "coverage_from"), opt_date(&plan, "coverage_from"), opt_date(&plan, "coverage_to")) {
            if from < p_from || from > p_to {
                errors.push(FieldError::new("coverage_from", format!("must be within the plan's coverage, {p_from} to {p_to}")));
            } else if from < hc.ctx.today() && !full_access(hc.ctx, "BenefitEnrolment", &[Action::Create, Action::Write]) {
                errors.push(FieldError::new("coverage_from", "cannot be before today"));
            }
        }
        let dependants = rows(doc, "dependants").len() as i64;
        if dependants > 0 && plan.get("covers_dependants").and_then(Value::as_bool) != Some(true) {
            errors.push(FieldError::new("dependants", "this plan does not cover dependants"));
        } else if let Some(most) = plan.get("max_dependants").and_then(Value::as_i64)
            && dependants > most
        {
            errors.push(FieldError::new("dependants", format!("this plan covers at most {most}")));
        }
        if !errors.is_empty() {
            return Err(Error::Validation(errors));
        }
        // One draft or active enrolment per employee and plan, checked under the employee's row lock on every save and on
        // submit. No unique index: an Ended enrolment stays submitted, and a new one in the same plan must be possible.
        let emp = id(doc, "employee").ok_or_else(|| Error::field("employee", "is required"))?;
        hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "Employee", emp, true).await?;
        let other: Option<i16> = sqlx::query_scalar(
            "select docstatus::int2 from e_benefit_enrolment where tenant_id = $1 and employee = $2 and plan = $3 and id <> $4 \
             and (docstatus = 0 or (docstatus = 1 and status = 'Active')) order by docstatus desc limit 1",
        )
        .bind(hc.ctx.tenant)
        .bind(emp)
        .bind(id(doc, "plan"))
        .bind(id(doc, "id").unwrap_or_default())
        .fetch_optional(&mut **hc.tx)
        .await?;
        match other {
            Some(1) => Err(Error::field("plan", "is already enrolled in this plan")),
            Some(_) => Err(Error::field("plan", "already has a draft for this plan")),
            None => Ok(()),
        }
    }

    async fn before_submit(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        let plan = Self::plan(hc, doc).await?;
        let emp = employee_of(hc, doc).await?;
        if !full_access(hc.ctx, "BenefitEnrolment", &[Action::Submit]) {
            may_enrol_self(&emp, &plan, hc.ctx.today()).map_err(Error::invalid)?;
        }
        let from = opt_date(doc, "coverage_from").ok_or_else(|| Error::field("coverage_from", "is required"))?;
        let employed = s(&emp, "status") == Some("Active")
            && opt_date(&emp, "date_of_joining").is_some_and(|j| j <= from)
            && opt_date(&emp, "relieving_date").is_none_or(|r| r >= from);
        if !employed {
            return Err(Error::field("coverage_from", "the employee is not active and employed on this day"));
        }
        Ok(())
    }

    async fn on_submit(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let plan = Self::plan(hc, doc).await?;
        let me = id(doc, "id").ok_or_else(|| Error::internal("enrolment without id"))?;
        let (Some(from), Some(to)) = (opt_date(doc, "coverage_from"), opt_date(doc, "coverage_to")) else {
            return Err(Error::field("coverage_from", "is required"));
        };
        // Never for a period already paid: from the first day after the last regular slip submitted, at the earliest.
        let first_unpaid = paid_through(hc, id(doc, "employee")).await?.map(|p| p + Duration::days(1));
        let from = first_unpaid.map_or(from, |u| u.max(from));
        let mut v = Doc::new();
        set(&mut v, "status", "Active");
        if from <= to {
            let (mine, theirs) = (d(doc, "employee_contribution"), d(doc, "employer_contribution"));
            if mine > Decimal::ZERO {
                let a = Self::make(hc, doc, id(&plan, "deduction_component"), mine, from).await?;
                set(&mut v, "deduction", a.to_string());
            }
            if theirs > Decimal::ZERO {
                let a = Self::make(hc, doc, id(&plan, "employer_component"), theirs, from).await?;
                set(&mut v, "employer_share", a.to_string());
            }
        }
        hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "BenefitEnrolment", me, v).await
    }

    async fn before_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let last_paid = paid_through(hc, id(doc, "employee")).await?;
        for link in ["deduction", "employer_share"] {
            let Some(a) = lookup(hc, "AdditionalSalary", id(doc, link)).await? else { continue };
            if a.get("docstatus").and_then(Value::as_i64) == Some(1) && last_paid.is_some_and(|p| opt_date(&a, "payroll_date").is_some_and(|f| p >= f)) {
                return Err(Error::invalid("contributions were already taken in a salary slip: end the enrolment instead"));
            }
        }
        Ok(())
    }

    async fn on_cancel(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        for link in ["deduction", "employer_share"] {
            let Some(a) = lookup(hc, "AdditionalSalary", id(doc, link)).await? else { continue };
            if a.get("docstatus").and_then(Value::as_i64) == Some(1) {
                hc.kernel.cancel_tx(&sys(hc.ctx), hc.tx, "AdditionalSalary", id(&a, "id").unwrap_or_default(), None).await?;
            }
        }
        let mut v = Doc::new();
        set(&mut v, "status", "Cancelled");
        hc.kernel.set_values_tx(&sys(hc.ctx), hc.tx, "BenefitEnrolment", id(doc, "id").unwrap_or_default(), v).await
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        match name {
            "end" => Self::end(hc, doc).await.map(Some),
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(v: Value) -> Doc {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn who_may_enrol_themselves_and_when() {
        let day = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        let emp = doc(json!({"date_of_joining": "2026-01-01", "employment_type": "00000000-0000-0000-0000-000000000001"}));
        let plan = doc(json!({"waiting_period_days": 30, "enrolment_opens": "2026-06-01", "enrolment_closes": "2026-06-30", "new_joiner_days": 10}));
        assert_eq!(may_enrol_self(&emp, &plan, day("2026-01-15")), Err("you can enrol from 2026-01-31".into()), "inside the waiting period");
        assert!(may_enrol_self(&emp, &plan, day("2026-02-05")).is_ok(), "a new joiner inside their days");
        assert_eq!(may_enrol_self(&emp, &plan, day("2026-03-01")), Err("enrolment for this plan is closed".into()));
        assert!(may_enrol_self(&emp, &plan, day("2026-06-15")).is_ok(), "inside the window");
        assert!(may_enrol_self(&emp, &plan, day("2026-07-01")).is_err(), "after it closes");
        let only = doc(json!({"eligible_types": [{"employment_type": "00000000-0000-0000-0000-000000000002"}]}));
        assert_eq!(may_enrol_self(&emp, &only, day("2026-06-15")), Err("this plan is not for your employment type".into()));
        assert!(same(Some(&json!("500")), Some(&json!("500.00"))) && !same(Some(&json!("500")), Some(&json!("400"))));
        assert!(same(None, Some(&Value::Null)) && same(Some(&json!("")), None));
    }
}
