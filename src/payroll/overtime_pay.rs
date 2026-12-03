//! Overtime paid through payroll (hr-10): an approved request under a rule that pays makes one additional salary,
//! hours x multiplier x the hourly rate (the base of the assignment in force on the day over the rule's hours in a pay
//! period), exact and rounded to the company currency's precision, in the first pay period not yet paid.

use super::{assignment_on, paid_through};
use crate::opt_date;
use chrono::{Duration, NaiveDate};
use ferrum_domain::util::{company, d, elevated, id, money, round, s, set, sys};
use ferrum_kernel::{Doc, Error, HookCtx, Result};
use rust_decimal::Decimal;
use uuid::Uuid;

/// The pay for `hours` at `base` per period over `per_period` hours, times `multiplier`, at `places` decimals.
pub(crate) fn pay_for(hours: Decimal, multiplier: Decimal, base: Decimal, per_period: Decimal, places: u32) -> Decimal {
    round(hours * multiplier.max(Decimal::ONE) * base / per_period, places)
}

/// Makes and submits the additional salary paying approved overtime request `req` under `rule`: its id and amount.
pub(crate) async fn pay(hc: &mut HookCtx<'_>, req: &Doc, rule: &Doc) -> Result<(Uuid, Decimal)> {
    let emp = id(req, "employee").ok_or_else(|| Error::internal("overtime request without employee"))?;
    let day = opt_date(req, "work_date").ok_or_else(|| Error::internal("overtime request without day"))?;
    let component = id(rule, "pay_salary_component").ok_or_else(|| Error::field("rule", "names no earning to pay overtime as"))?;
    let per_period = d(rule, "pay_hours_per_period");
    if per_period <= Decimal::ZERO {
        return Err(Error::field("rule", "names no hours in a pay period"));
    }
    let ssa = assignment_on(hc, emp, day)
        .await?
        .ok_or_else(|| Error::invalid(format!("no salary structure assignment is in force on {day}: the overtime cannot be paid")))?;
    let cid = id(req, "company").ok_or_else(|| Error::internal("overtime request without company"))?;
    let co = company(hc.kernel, &sys(hc.ctx), hc.tx, cid).await?;
    let amount = pay_for(d(req, "hours"), d(rule, "multiplier"), d(&ssa, "base"), per_period, co.precision);
    if amount <= Decimal::ZERO {
        return Err(Error::invalid("this overtime comes to nothing at the assignment's base"));
    }
    // In the period of the day worked, or the first one not yet paid when that one was.
    let from = first_unpaid(paid_through(hc, Some(emp)).await?, day);
    let number = s(req, "number").unwrap_or_default().to_string();
    let mut a = Doc::new();
    set(&mut a, "employee", emp.to_string());
    set(&mut a, "salary_component", component.to_string());
    set(&mut a, "amount", money(amount));
    set(&mut a, "payroll_date", from.to_string());
    set(&mut a, "reason", format!("Overtime request {number} ({} hours on {day})", d(req, "hours").normalize()));
    set(&mut a, "ref_doctype", "Overtime Request");
    set(&mut a, "ref_docname", number);
    // The approver holds no right on additional salaries; the record still names them as its maker.
    let user = elevated(hc.ctx);
    let made = hc.kernel.insert_tx(&user, hc.tx, "AdditionalSalary", a).await?;
    let made = id(&made, "id").ok_or_else(|| Error::internal("additional salary without id"))?;
    hc.kernel.submit_tx(&user, hc.tx, "AdditionalSalary", made, None).await?;
    Ok((made, amount))
}

/// The payroll date for pay earned on `day`: that day, or the day after the last period paid when that is later.
fn first_unpaid(paid_through: Option<NaiveDate>, day: NaiveDate) -> NaiveDate {
    paid_through.map_or(day, |p| (p + Duration::days(1)).max(day))
}

/// Takes the pay of a cancelled request back: its additional salary is cancelled, which payroll refuses once a
/// submitted slip paid it (cancel or correct the slip first).
pub(crate) async fn take_back(hc: &mut HookCtx<'_>, req: &Doc) -> Result<()> {
    let Some(a) = id(req, "pay_additional_salary") else { return Ok(()) };
    let a = hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "AdditionalSalary", a, true).await?;
    if a.get("docstatus").and_then(serde_json::Value::as_i64) == Some(1) {
        hc.kernel.cancel_tx(&sys(hc.ctx), hc.tx, "AdditionalSalary", id(&a, "id").unwrap_or_default(), None).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overtime_pay_is_exact_at_the_currency_s_precision() {
        let n = |v: &str| v.parse::<Decimal>().unwrap();
        // 2 h x 1.5 x 100,000 / 208 = 1,442.3076923...
        assert_eq!(pay_for(n("2"), n("1.5"), n("100000"), n("208"), 2), n("1442.31"));
        assert_eq!(pay_for(n("1"), n("1.5"), n("100000"), n("208"), 0), n("721"), "a currency of whole units");
        assert_eq!(pay_for(n("1"), n("0.5"), n("208"), n("208"), 2), n("1.00"), "never less than the hour itself");
        let day = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();
        assert_eq!(first_unpaid(None, day("2026-09-14")), day("2026-09-14"));
        assert_eq!(first_unpaid(Some(day("2026-09-30")), day("2026-09-14")), day("2026-10-01"), "September was paid");
        assert_eq!(first_unpaid(Some(day("2026-08-31")), day("2026-09-14")), day("2026-09-14"));
    }
}
