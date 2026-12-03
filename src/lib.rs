//! HR and payroll: employees, attendance, shifts, leave, expense claims, recruitment, appraisals,
//! salary structures and payroll posting.
//!
//! Records about an employee carry the employee's sign-in email in `employee_user` (copied from
//! the employee and listed as the entity's owner field), so employees see their own leave,
//! attendance, claims and salary slips whoever created them. Money posts through the domain
//! ledger; the ledger has no employee party, so employee balances live on dedicated accounts and
//! every line names its source document (`against`).
//!
//! "Today" is the workspace's day, from the request's context (`Ctx::today`), never the UTC day:
//! what is posted or dated today lands on the day it is where the workspace is.

mod attendance;
mod calendar;
mod documents;
mod engagement;
mod expense;
mod gate;
mod keys;
mod leave;
mod ledger;
mod mobile;
mod overtime;
mod payroll;
mod people;
mod reports;
mod roster;
mod settlement;
mod sign;
mod site;
mod talent;

use chrono::NaiveDate;
use ferrum_domain::reports::ReportSource;
use ferrum_domain::util::{get, id, s, sys};
use ferrum_kernel::{Access, Action, Ctx, Doc, Error, HookCtx, HookRegistry, Kernel, Result};
use std::sync::Arc;
use uuid::Uuid;

/// The connector packages with ERP: expense claims and advances (`hr_erp`) and payroll's postings
/// (`payroll_erp`), which the connector app `hr-erp` installs.
pub const HR_ERP: &str = "hr_erp";
pub const PAYROLL_ERP: &str = "payroll_erp";

/// Registers this app's hooks. Call it inside the platform's registration of the app, `hooks.app("hr", …)`: it takes
/// its own vault handle there, which its calls to other apps' operations present (`keys.rs`, `gate.rs`).
pub fn register(h: &mut HookRegistry) {
    let site: Arc<dyn ferrum_kernel::Site> = Arc::new(site::HrSite);
    keys::remember(&site, h.vault());
    // First, so a refused self-service write fails before any other check. Every hook's
    // `before_validate` (which may derive the employee) still runs before any `validate`.
    people::register_self_service(h);
    people::register(h);
    attendance::register(h);
    leave::register(h);
    expense::register(h);
    talent::register(h);
    roster::register(h);
    h.add_event_sink(Arc::new(attendance::EdgePunches));
    h.scoped(&[sign::PACKAGE.to_string()], |h| {
        h.add_event_sink(Arc::new(sign::SignEvents));
    });
    h.scoped(&[mobile::PACKAGE.to_string()], |h| {
        h.add_event_sink(Arc::new(mobile::MobileEvents));
    });
    overtime::register(h);
    h.register("EmployeeDocument", Arc::new(documents::DocumentHook));
    payroll::register(h);
    engagement::register(h);
    h.add_site("hr", site);
}

/// This package's reports.
pub fn reports() -> Vec<Arc<dyn ReportSource>> {
    vec![Arc::new(reports::HrReports)]
}

/// One workspace's upkeep, which the platform runs about once a minute where HR or payroll is installed, on whichever
/// replica is free, and may run again: attendance from check-ins for finished shifts, expiry of ended leave
/// allocations, the leaves that policies accrue (once a day), closing job openings past their closing date, and leavers:
/// Left once their last working day has passed, then their sign-in ended.
pub async fn maintenance(k: &Kernel, tenant: Uuid) -> Result<()> {
    upkeep(k, tenant).await
}

/// [`maintenance`]'s work: a workspace without HR is left alone, and a job that fails is logged without stopping the
/// others.
pub async fn upkeep(k: &Kernel, tenant: Uuid) -> Result<()> {
    let schema = match k.registry.schema(tenant).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(%tenant, "hr upkeep skipped: {e}");
            return Ok(());
        }
    };
    if schema.entity("ShiftType").is_none() {
        return Ok(());
    }
    let ctx = Ctx::system(tenant, schema);
    let results = [
        ("attendance", attendance::auto_attendance(k, &ctx).await),
        ("leave expiry", leave::expire_allocations(k, &ctx).await),
        ("leave accrual", leave::accrue_leaves(k, &ctx).await),
        ("job openings", talent::close_openings(k, &ctx).await),
        ("training expiry", talent::warn_training_expiring(k, &ctx).await),
        ("leavers", people::offboard_leavers(k, &ctx).await),
        ("document expiry", documents::warn_expiring(k, &ctx).await),
        ("overdue tasks", people::remind_overdue_tasks(k, &ctx).await),
    ];
    for (what, r) in results {
        if let Err(e) = r {
            tracing::warn!(%tenant, "hr upkeep ({what}) failed: {e}");
        }
    }
    Ok(())
}

/// An optional date field.
pub(crate) fn opt_date(doc: &Doc, k: &str) -> Option<NaiveDate> {
    s(doc, k).and_then(|v| ferrum_kernel::value::parse_date(&v[..v.len().min(10)]).ok())
}

/// A record read with engine rights; `None` when absent (link validation reports bad ids).
pub(crate) async fn lookup(hc: &mut HookCtx<'_>, entity: &str, record: Option<Uuid>) -> Result<Option<Doc>> {
    let Some(record) = record else { return Ok(None) };
    match hc.kernel.get_tx(&sys(hc.ctx), hc.tx, entity, record, false).await {
        Ok(doc) => Ok(Some(doc)),
        Err(Error::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The saved version of the document being validated (`None` while it is being created).
pub(crate) async fn stored(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<Option<Doc>> {
    let entity = hc.entity.def.name.clone();
    lookup(hc, &entity, id(doc, "id")).await
}

/// The employee a document is about.
pub(crate) async fn employee_of(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<Doc> {
    let emp = id(doc, "employee").ok_or_else(|| Error::field("employee", "is required"))?;
    get(hc.kernel, hc.ctx, hc.tx, "Employee", emp).await
}

/// Copies the employee's company onto a document about them (company-scoped documents follow
/// their employee). Returns the employee when one is set.
pub(crate) async fn stamp_company(hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<Option<Doc>> {
    let emp = lookup(hc, "Employee", id(doc, "employee")).await?;
    if let Some(e) = &emp {
        doc.insert("company".into(), e.get("company").cloned().unwrap_or_default());
    }
    Ok(emp)
}

/// The approver named on the employee (`field`), else the user of the employee they report to.
pub(crate) async fn default_approver(hc: &mut HookCtx<'_>, emp: &Doc, field: &str) -> Result<Option<String>> {
    if let Some(a) = s(emp, field) {
        return Ok(Some(a.to_string()));
    }
    let manager = lookup(hc, "Employee", id(emp, "reports_to")).await?;
    Ok(manager.and_then(|m| s(&m, "user").map(str::to_string)))
}

/// The id of the user signing in with `email`.
pub(crate) async fn user_id(hc: &mut HookCtx<'_>, email: &str) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar("select id from app_user where tenant_id = $1 and email = $2::citext and is_active")
        .bind(hc.ctx.tenant)
        .bind(email)
        .fetch_optional(&mut **hc.tx)
        .await?)
}

/// Whether `field` of `entity` shows to the caller on every record of it, not only on the records some narrower
/// rule of theirs reaches (S9 R13): what code reads by SQL across people (a report's column, a payroll file) shows a
/// grouped field only then, or, with `own`, when the rows are the caller's own.
pub(crate) fn reads_everyones(ctx: &Ctx, entity: &str, field: &str, own: bool) -> bool {
    ctx.schema.entity(entity).is_some_and(|e| ferrum_kernel::query::readable(ctx, e, field)) && (own || full_access(ctx, entity, &[Action::Read]))
}

/// Whether the caller works on every record of the current entity (not only their own).
pub(crate) fn full_access(ctx: &Ctx, entity: &str, actions: &[Action]) -> bool {
    ctx.is_admin || ctx.is_system || actions.iter().any(|a| ctx.perms.access(entity, *a) == Access::All)
}

/// Whether the caller only works on their own records of the current entity (self-service):
/// such callers cannot choose approvers or accounts, which take their defaults.
pub(crate) fn self_service(ctx: &Ctx, entity: &str) -> bool {
    !full_access(ctx, entity, &[Action::Create, Action::Write])
}

/// Approvals come from the approver named on the document, an HR manager or an administrator;
/// nobody else decides on a document about themselves.
pub(crate) fn require_approver(ctx: &Ctx, doc: &Doc, approver: Option<&str>, what: &str) -> Result<()> {
    if ctx.is_system || ctx.has_role("HR Manager") {
        return Ok(());
    }
    if s(doc, "employee_user").is_some_and(|u| u.eq_ignore_ascii_case(&ctx.email)) {
        return Err(Error::Forbidden(format!("you cannot decide on your own {what} request")));
    }
    if approver.is_some_and(|a| a.eq_ignore_ascii_case(&ctx.email)) {
        return Ok(());
    }
    Err(Error::Forbidden(match approver {
        Some(a) => format!("only the {what} approver ({a}) or an HR manager can approve, reject or cancel this"),
        None => format!("no {what} approver is set; an HR manager must decide"),
    }))
}

/// The notification kinds app.yaml declares (`shell.notification`), each in the bar and by email
/// unless the person chose otherwise.
pub const LEAVE_REQUEST: &str = "hr.leave_request";
pub const LEAVE_DECISION: &str = "hr.leave_decision";
pub const EXPENSE_REQUEST: &str = "hr.expense_request";
pub const EXPENSE_DECISION: &str = "hr.expense_decision";
pub const ATTENDANCE_REQUEST: &str = "hr.attendance_request";
pub const ATTENDANCE_DECISION: &str = "hr.attendance_decision";

/// A notification of `kind` to the user signing in with `email` (not to the caller themselves).
pub(crate) async fn notify(hc: &mut HookCtx<'_>, email: Option<&str>, kind: &str, title: &str, record: Uuid) -> Result<()> {
    let Some(email) = email else { return Ok(()) };
    let Some(user) = user_id(hc, email).await? else { return Ok(()) };
    if user == hc.ctx.user {
        return Ok(());
    }
    let entity = hc.entity.def.name.clone();
    let default = ferrum_kernel::notify::declared_default(&["inapp", "email"]);
    ferrum_kernel::notify::send_kind(hc.tx, hc.ctx.tenant, user, kind, default, title, None, Some(&entity), Some(record)).await?;
    Ok(())
}

include!(concat!(env!("OUT_DIR"), "/packages.rs"));
include!(concat!(env!("OUT_DIR"), "/ui.rs"));

/// This app's manifest (`app.yaml`).
pub const MANIFEST: &str = include_str!("../app.yaml");

/// The manifest of the connector app with ERP (`connectors/erp/app.yaml`). It ships with HR.
pub const CONNECTOR_MANIFEST: &str = include_str!("../connectors/erp/app.yaml");

/// The manifest of the connector app with Sign (`connectors/sign/app.yaml`): its package is `hr_sign`. It ships with HR.
pub const SIGN_CONNECTOR_MANIFEST: &str = include_str!("../connectors/sign/app.yaml");

/// The manifest of the connector app with Forms (`connectors/forms/app.yaml`): its package is `hr_forms`. It ships with HR.
pub const FORMS_CONNECTOR_MANIFEST: &str = include_str!("../connectors/forms/app.yaml");

/// The manifest of the connector app with Telecom (`connectors/telecom/app.yaml`): its package is `hr_telecom`. It ships
/// with HR.
pub const TELECOM_CONNECTOR_MANIFEST: &str = include_str!("../connectors/telecom/app.yaml");

/// This app's metadata packages, embedded at build time.
pub fn packages() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    ferrum_meta::catalog::load_embedded(EMBEDDED)
}

#[cfg(test)]
mod interface_tests {
    use super::*;

    #[test]
    fn the_interface_is_a_release_the_platform_takes() {
        let m = ferrum_apps::AppManifest::parse(MANIFEST).expect("app.yaml");
        assert_eq!(m.routes(), vec![("people".to_string(), vec![])]);
        let files = UI.iter().map(|(p, b)| (p.to_string(), b.to_vec())).collect();
        let ui = ferrum_apps::ui::prepare("hr", files).expect("ui/dist is an interface release");
        assert!(UI.iter().any(|(p, _)| *p == "index.html") && !UI.iter().any(|(p, _)| p.starts_with('.')), "{}", ui.digest);
        ferrum_apps::AppManifest::parse(CONNECTOR_MANIFEST).expect("connectors/erp/app.yaml");
        ferrum_apps::AppManifest::parse(SIGN_CONNECTOR_MANIFEST).expect("connectors/sign/app.yaml");
        ferrum_apps::AppManifest::parse(FORMS_CONNECTOR_MANIFEST).expect("connectors/forms/app.yaml");
        ferrum_apps::AppManifest::parse(TELECOM_CONNECTOR_MANIFEST).expect("connectors/telecom/app.yaml");
    }

    #[test]
    fn the_erp_crate_is_a_dev_dependency_only() {
        let manifest = include_str!("../Cargo.toml");
        let deps = manifest.split("[dependencies]").nth(1).expect("[dependencies]");
        let deps = deps.split("\n[").next().unwrap_or_default();
        assert!(!deps.contains("ferrum-app-erp"), "HR reaches ERP through its operations, not its crate:\n{deps}");
    }
}
