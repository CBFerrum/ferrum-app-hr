//! End-to-end HR and payroll tests against a real PostgreSQL (`FERRUM_HR_TEST_DATABASE_URL`,
//! default `postgres://ferrum:ferrum@localhost:5432/ferrum_hr_test`). The database is reset once;
//! each scenario runs in its own tenant, so they run side by side like real customers.
//!
//! Users sign in with real roles (HR manager, leave/expense approver, employee, payroll manager,
//! accountant, attendance device) and drive the documents through the kernel API.

use ferrum_kernel::customize::NewCustomization;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, ListQuery};
use ferrum_meta::Catalog;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use uuid::Uuid;

/// HR's connector packages with apps this suite does not load (each has its own suite).
const ELSEWHERE: &[&str] = &["hr_sign", "hr_forms", "hr_telecom"];

const PW: &str = "Correct-Horse-9";

static RT: LazyLock<tokio::runtime::Runtime> =
    // Same runtime shape as the server: unoptimized async hook chains need more than 2 MiB.
    LazyLock::new(|| tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap());
static KERNEL: tokio::sync::OnceCell<Arc<Kernel>> = tokio::sync::OnceCell::const_new();
static OLD_KERNEL: tokio::sync::OnceCell<Arc<Kernel>> = tokio::sync::OnceCell::const_new();

/// Files kept in memory (a payroll run's bank files).
#[derive(Default)]
struct MemFiles(std::sync::Mutex<HashMap<String, Vec<u8>>>);

#[async_trait::async_trait]
impl ferrum_kernel::files::FileStore for MemFiles {
    async fn put(&self, key: &str, data: &[u8]) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().insert(key.to_string(), data.to_vec());
        Ok(())
    }
    async fn get(&self, key: &str) -> ferrum_kernel::Result<Vec<u8>> {
        self.0.lock().unwrap().get(key).cloned().ok_or_else(|| Error::NotFound("object".into()))
    }
    async fn delete(&self, key: &str) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}

fn test_url() -> String {
    std::env::var("FERRUM_HR_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_hr_test".into())
}

async fn kernel() -> Arc<Kernel> {
    KERNEL.get_or_init(|| boot(test_url(), None)).await.clone()
}

/// A second kernel, on its own database (the suite's name with `_old`, made when missing), whose ERP offers
/// `accounting` at `0.4.3`: older than HR's connector was built for.
async fn older_accounting_kernel() -> Arc<Kernel> {
    OLD_KERNEL
        .get_or_init(|| async {
            let url = test_url();
            let (server, name) = url.rsplit_once('/').expect("a database url");
            let name = format!("{}_old", name.split('?').next().unwrap_or(name));
            let admin = Db::connect(DbConfig { url: url.clone(), max_connections: 1, ..Default::default() }).await.expect("connect");
            let there: Option<i32> = sqlx::query_scalar("select 1 from pg_database where datname = $1").bind(&name).fetch_optional(&admin.pool).await.unwrap();
            if there.is_none() {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!("create database {name}"))).execute(&admin.pool).await.expect("create the second database");
            }
            boot(format!("{server}/{name}"), Some("0.4.3")).await
        })
        .await
        .clone()
}

/// A kernel with ERP and HR registered as the server does; `accounting` at another version when given.
async fn boot(url: String, accounting: Option<&str>) -> Arc<Kernel> {
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 24, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; drop schema if exists vault cascade; create schema public;").execute(&db.pool).await.expect("reset");
    // The vault, open: a connection's secrets (the clock's token) are kept there.
    let opener = ferrum_kernel::vault::Opener {
        database_url: url.clone(),
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    };
    ferrum_kernel::vault::open(&db, opener, false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    packages.extend(ferrum_app_hr::packages().expect("app packages").into_iter().filter(|p| !ELSEWHERE.contains(&p.name())));
    if let Some(v) = accounting {
        packages.iter_mut().filter(|p| p.manifest.package == "accounting").for_each(|p| p.manifest.version = v.to_string());
    }
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    hooks.app("erp", &[], ferrum_app_erp::register);
    for source in ferrum_app_erp::reports().into_iter().filter(|_| accounting.is_none()) {
        ferrum_domain::reports::add_source(source);
    }
    // HR as the server registers it: its own vault handle, and its packages its own (their `uses` are HR's).
    let hr_packages: Vec<String> =
        ferrum_app_hr::packages().unwrap().iter().map(|p| p.name().to_string()).filter(|p| !ELSEWHERE.contains(&p.as_str())).collect();
    hooks.app("hr", &hr_packages, ferrum_app_hr::register);
    hooks.own("hr", &hr_packages);
    for source in ferrum_app_hr::reports().into_iter().filter(|_| accounting.is_none()) {
        ferrum_domain::reports::add_source(source);
    }
    let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
    k.set_file_store(Arc::new(MemFiles::default()));
    ferrum_domain::maintenance(&k).await.expect("journal partitions");
    k
}

fn run<F: std::future::Future<Output = ()> + Send + 'static>(scenario: F) {
    RT.block_on(async { tokio::spawn(scenario).await.unwrap() });
}

#[test]
fn leave_management() {
    run(leave_scenario());
}

#[test]
fn attendance_from_checkins() {
    run(attendance_scenario());
}

#[test]
fn attendance_requests() {
    run(attendance_request_scenario());
}

#[test]
fn leave_accrual() {
    run(accrual_scenario());
}

#[test]
fn approvals_calendar_directory_and_careers() {
    run(site_scenario());
}

#[test]
fn expense_claims_and_advances() {
    run(expense_scenario());
}

#[test]
fn payroll_run() {
    run(payroll_scenario());
}

/// Every action of the four packages, as the capability id the gate lists it under.
const CONTRACT_IDS: [&str; 56] = [
    "hr.shift_roster.fill",
    "hr.shift_roster.publish",
    "hr.shift_swap_request.accept",
    "hr.shift_swap_request.decline",
    "hr.employee.record_training",
    "hr.appraisal_cycle.start",
    "hr.appraisal_cycle.create_appraisals",
    "hr.appraisal_cycle.close",
    "hr.appraisal.submit_self_review",
    "hr.appraisal.complete_manager_review",
    "hr.appraisal.send_back",
    "hr.appraisal.set_goal",
    "hr.employee.issue_appointment_letter",
    "hr.employee.issue_employment_certificate",
    "hr.employee.issue_warning_letter",
    "hr.employee.request_letter",
    "hr.employee_onboarding.apply_checklist",
    "hr.employee_separation.apply_checklist",
    "hr.employee_separation.issue_relieving_letter",
    "hr.job_offer.issue_offer_letter",
    "payroll.salary_structure_assignment.issue_salary_certificate",
    "payroll.salary_slip.mail_payslip",
    "hr.holiday_list.add_weekly_offs",
    "hr.shift_type.mark_attendance",
    "hr.leave_policy.assign_allocations",
    "hr.leave_policy.accrue",
    "hr.employee_document.verify",
    "hr.job_offer.accept",
    "hr.job_offer.reject",
    "hr.job_offer.make_employee",
    "payroll.salary_structure.set_active",
    "payroll.employee_tax_exemption_declaration.verify_proofs",
    "payroll.additional_salary.stop_or_change",
    "payroll.payroll_entry.get_employees",
    "payroll.payroll_entry.create_salary_slips",
    "payroll.payroll_entry.submit_salary_slips",
    "payroll.salary_slip.choose_late_changes",
    "payroll.salary_slip.make_correction",
    "payroll.salary_slip.hold_salary",
    "payroll.salary_slip.release_salary",
    "hr_erp.expense_claim.get_advances",
    "hr_erp.expense_claim.make_payment_entry",
    "hr_erp.employee_advance.make_payment_entry",
    "hr_erp.employee_advance.make_return_entry",
    "hr_erp.full_and_final_statement.get_outstanding",
    "hr_erp.full_and_final_statement.make_payment_entry",
    "payroll_erp.employee_loan.defer_instalment",
    "payroll_erp.employee_loan.repay",
    "payroll_erp.employee_loan.write_off",
    "hr_erp.company.setup_hr_accounts",
    "hr_erp.employee_separation.make_full_and_final",
    "payroll_erp.payroll_entry.make_bank_entry",
    "payroll_erp.payroll_entry.record_payment_elsewhere",
    "payroll_erp.payroll_entry.undo_payment_elsewhere",
    "payroll_erp.payroll_entry.bank_file",
    "payroll.benefit_enrolment.end",
];

/// Actions that only read, offered to other apps.
const LOOKUP_IDS: [&str; 2] = ["hr.company.find_employee", "hr.company.people"];

#[test]
fn every_action_says_what_done_means() {
    run(async {
        let t = T::new("hrcontract").await;
        let catalog = t.k.catalog(&t.admin);
        for id in CONTRACT_IDS {
            let c = catalog.iter().find(|c| c.id == id).unwrap_or_else(|| panic!("{id} is not in the catalog"));
            assert!(!c.completion.ends_with("is done, committed with this receipt"), "{id} still has the derived promise: {}", c.completion);
            assert_eq!(serde_json::to_value(c.effect).unwrap(), json!("transactional_action"), "{id}");
        }
        for id in LOOKUP_IDS {
            let c = catalog.iter().find(|c| c.id == id).unwrap_or_else(|| panic!("{id} is not in the catalog"));
            assert!(!c.completion.ends_with("is done, committed with this receipt"), "{id}: {}", c.completion);
            assert_eq!(serde_json::to_value(c.effect).unwrap(), json!("query"), "{id}");
        }
        let actions: Vec<&str> = catalog
            .iter()
            .filter(|c| serde_json::to_value(&c.operation).unwrap()["op"] == json!("action"))
            .filter(|c| ["hr.", "payroll.", "hr_erp.", "payroll_erp."].iter().any(|p| c.id.starts_with(p)))
            .map(|c| c.id.as_str())
            .collect();
        for id in &actions {
            assert!(CONTRACT_IDS.contains(id) || LOOKUP_IDS.contains(id), "{id} is an action of HR or payroll with no contract here");
        }
        assert_eq!(actions.len(), CONTRACT_IDS.len() + LOOKUP_IDS.len(), "{actions:?}");
    });
}

#[test]
fn undo_actions_are_named() {
    run(async {
        let t = T::new("hrundo").await;
        let catalog = t.k.catalog(&t.admin);
        let undo = |id: &str| catalog.iter().find(|c| c.id == id).unwrap_or_else(|| panic!("{id}")).compensate_with.clone();
        assert_eq!(undo("payroll.salary_slip.hold_salary").as_deref(), Some("payroll.salary_slip.release_salary"));
        assert_eq!(undo("payroll_erp.payroll_entry.record_payment_elsewhere").as_deref(), Some("payroll_erp.payroll_entry.undo_payment_elsewhere"));
    });
}

#[test]
fn an_action_through_the_gate_is_done_once() {
    run(async {
        let t = T::new("hrgate").await;
        let hr = t.user("hr@hrgate.test", &["HR Manager"]).await;
        let me = t.user("me@hrgate.test", &["Employee"]).await;
        let dept = t.ins(&hr, "Department", json!({"department_name": "Engineering", "company": t.c()})).await;
        let eng = t.ins(&hr, "Designation", json!({"designation_name": "Engineer"})).await;
        let opening = t
            .ins(
                &hr,
                "JobOpening",
                json!({"job_title": "Backend Engineer", "company": t.c(), "designation": eng["id"], "department": dept["id"], "vacancies": 1, "publish": true}),
            )
            .await;
        let applicant = t.ins(&hr, "JobApplicant", json!({"applicant_name": "Kiran Rao", "email_id": "kiran@mail.test", "job_opening": opening["id"]})).await;
        let offer = t
            .ins_submit(
                &hr,
                "JobOffer",
                json!({"job_applicant": applicant["id"], "company": t.c(), "offer_date": "2026-10-10", "expected_joining_date": "2026-10-20", "ctc": "1800000"}),
            )
            .await;
        let accept = |key: Option<&str>| {
            let inv = ferrum_kernel::capability::Invocation::new("hr.job_offer.accept", json!({"id": offer["id"]}));
            match key {
                Some(k) => inv.key(k),
                None => inv,
            }
        };
        assert_eq!(t.k.invoke(&me, accept(Some("accept-0"))).await.map_err(|e| e.code()).unwrap_err(), "forbidden", "an employee may not accept an offer");
        assert_eq!(t.k.invoke(&hr, accept(None)).await.map_err(|e| e.code()).unwrap_err(), "schema_invalid", "no key, no action");
        let first = t.k.invoke(&hr, accept(Some("accept-1"))).await.expect("accepted");
        assert_eq!((first.result.clone(), first.repeated), (json!({"status": "Accepted"}), false));
        let again = t.k.invoke(&hr, accept(Some("accept-1"))).await.expect("answered again");
        assert_eq!((again.result, again.repeated), (json!({"status": "Accepted"}), true));
    });
}

// ───────────── a completed training, through the gate (hr-2) ─────────────

fn record_training(emp: &Doc, params: Value) -> ferrum_kernel::capability::Invocation {
    ferrum_kernel::capability::Invocation::new("hr.employee.record_training", json!({"id": emp["id"], "params": params}))
}

fn as_id(v: &Value) -> Uuid {
    v.as_str().unwrap_or_else(|| panic!("not an id: {v}")).parse().unwrap()
}

async fn records_of(t: &T, emp: &Doc) -> Vec<Doc> {
    t.list(&t.admin, "TrainingRecord", json!({"employee": emp["id"]})).await
}

#[test]
fn a_completed_training_is_recorded_through_the_gate() {
    run(async {
        let t = T::new("hrrt1").await;
        let hr = t.user("hr@hrrt1.test", &["HR Manager"]).await;
        let asha = t.employee("Asha", json!({})).await;
        let r =
            t.k.invoke(&hr, record_training(&asha, json!({"program_name": "Data protection", "source": "lms:e1", "completed_on": "2026-03-01"})).key("t1"))
                .await
                .expect("recorded");
        assert_eq!((r.result["created"].clone(), r.repeated), (json!(true), false));
        let program = t.one("TrainingProgram", json!({"program_name": "Data protection"})).await;
        assert_eq!((program["company"].clone(), r.result["program"].clone()), (json!(t.c()), program["id"].clone()), "made in the employee's company");
        let rec = t.get("TrainingRecord", as_id(&r.result["training_record"])).await;
        assert_eq!(
            (rec["employee"].clone(), rec["company"].clone(), rec["completed_on"].clone(), rec["valid_until"].clone(), rec["source"].clone()),
            (asha["id"].clone(), json!(t.c()), json!("2026-03-01"), Value::Null, json!("lms:e1"))
        );
    });
}

#[test]
fn the_same_source_is_one_record() {
    run(async {
        let t = T::new("hrrt2").await;
        let hr = t.user("hr@hrrt2.test", &["HR Manager"]).await;
        let (asha, ravi) = (t.employee("Asha", json!({})).await, t.employee("Ravi", json!({})).await);
        let p = json!({"program_name": "Data protection", "source": "lms:e1", "completed_on": "2026-03-01"});
        let first = t.k.invoke(&hr, record_training(&asha, p.clone()).key("t1")).await.expect("recorded");
        let again = t.k.invoke(&hr, record_training(&asha, p.clone()).key("t1")).await.expect("answered");
        assert_eq!((again.repeated, again.result.clone()), (true, first.result.clone()), "the same key is answered");
        let other_key = t.k.invoke(&hr, record_training(&asha, p.clone()).key("t2")).await.expect("answered by the record");
        assert_eq!(
            (other_key.repeated, other_key.result["created"].clone(), other_key.result["training_record"].clone()),
            (false, json!(false), first.result["training_record"].clone()),
            "a new key with the same source finds the first record"
        );
        assert_eq!(records_of(&t, &asha).await.len(), 1);
        let theirs = t.k.invoke(&hr, record_training(&ravi, p).key("t3")).await.expect("recorded for Ravi");
        assert_eq!(theirs.result["created"], json!(true));
        assert_ne!(theirs.result["training_record"], first.result["training_record"]);
        assert_eq!(records_of(&t, &ravi).await.len(), 1, "another employee's source is their own");
    });
}

#[test]
fn only_hr_records_a_training() {
    run(async {
        let t = T::new("hrrt3").await;
        let me = t.user("asha@hrrt3.test", &["Employee"]).await;
        let asha = t.employee("Asha", json!({"user": "asha@hrrt3.test"})).await;
        let r = t.k.invoke(&me, record_training(&asha, json!({"program_name": "Data protection", "source": "self:1"})).key("t1")).await;
        assert_eq!(r.map_err(|e| e.code()).unwrap_err(), "forbidden", "an employee does not certify themselves");
        assert!(records_of(&t, &asha).await.is_empty());
    });
}

#[test]
fn validity_comes_from_the_program_unless_given() {
    run(async {
        let t = T::new("hrrt4").await;
        let hr = t.user("hr@hrrt4.test", &["HR Manager"]).await;
        let asha = t.employee("Asha", json!({})).await;
        t.ins(&t.admin, "TrainingProgram", json!({"program_name": "Forklift", "company": t.c(), "valid_for_months": 12})).await;
        let go = |source: &str, extra: Value| {
            let mut p = obj(json!({"program_name": "Forklift", "source": source, "completed_on": "2026-03-01"}));
            p.extend(obj(extra));
            record_training(&asha, Value::Object(p)).key(source)
        };
        let r = t.k.invoke(&hr, go("a", json!({}))).await.expect("from the program");
        assert_eq!(t.get("TrainingRecord", as_id(&r.result["training_record"])).await["valid_until"], json!("2027-03-01"));
        let r = t.k.invoke(&hr, go("b", json!({"valid_until": "2026-09-30"}))).await.expect("given");
        assert_eq!(t.get("TrainingRecord", as_id(&r.result["training_record"])).await["valid_until"], json!("2026-09-30"));
        refused(t.k.invoke(&hr, go("c", json!({"valid_until": "2026-01-01"}))).await, "valid_until");
        let tomorrow = (hr.today() + chrono::Days::new(1)).to_string();
        refused(t.k.invoke(&hr, go("d", json!({"completed_on": tomorrow}))).await, "completed_on");
        refused(t.k.invoke(&hr, go("e", json!({"program_name": "   "}))).await, "program_name");
        refused(t.k.invoke(&hr, record_training(&asha, json!({"program_name": "Forklift", "source": "lms: e1"})).key("f")).await, "source");
        assert_eq!(records_of(&t, &asha).await.len(), 2, "a refusal leaves nothing");
    });
}

#[test]
fn two_first_uses_of_a_program_name_make_one_program() {
    run(async {
        let t = T::new("hrrt5").await;
        let hr = t.user("hr@hrrt5.test", &["HR Manager"]).await;
        let (asha, ravi) = (t.employee("Asha", json!({})).await, t.employee("Ravi", json!({})).await);
        let p = json!({"program_name": "Ladder safety", "source": "lms:e9"});
        let (a, b) = tokio::join!(t.k.invoke(&hr, record_training(&asha, p.clone()).key("a")), t.k.invoke(&hr, record_training(&ravi, p).key("b")));
        let (a, b) = (a.expect("Asha's"), b.expect("Ravi's"));
        assert_eq!(a.result["program"], b.result["program"], "one program");
        assert_eq!(t.list(&t.admin, "TrainingProgram", json!({"program_name": "Ladder safety"})).await.len(), 1);
    });
}

#[test]
fn a_cancelled_session_deletes_its_records_on_the_record_path() {
    run(async {
        let t = T::new("hrrt6").await;
        let (asha, ravi) = (t.employee("Asha", json!({})).await, t.employee("Ravi", json!({})).await);
        let program = t.ins(&t.admin, "TrainingProgram", json!({"program_name": "Fire safety", "company": t.c()})).await;
        let session = t
            .ins_submit(
                &t.admin,
                "TrainingEvent",
                json!({"title": "Fire safety, March", "program": program["id"], "company": t.c(), "held_on": "2026-03-31",
                       "attendees": [{"employee": asha["id"], "result": "Passed"}, {"employee": ravi["id"], "result": "Passed"}]}),
            )
            .await;
        let made = t.list(&t.admin, "TrainingRecord", json!({"program": program["id"]})).await;
        assert_eq!(made.len(), 2);
        assert!(made.iter().all(|r| r["source"] == json!(format!("session:{}", uid(&session)))), "{made:?}");
        t.k.cancel(&t.admin, "TrainingEvent", uid(&session), None).await.expect("cancelled");
        assert!(t.list(&t.admin, "TrainingRecord", json!({"program": program["id"]})).await.is_empty());
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        let deletes: i64 = sqlx::query_scalar("select count(*) from audit_event where tenant_id = $1 and entity = 'TrainingRecord' and action = 'delete'")
            .bind(t.tenant)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(deletes, 2, "each record goes through the record path");
    });
}

// ───────────── mandatory training: who must hold it, and a warning before it lapses (hr-3) ─────────────

/// A training record made through the operation, `completed_on` and `valid_until` as given.
async fn held(t: &T, emp: &Doc, program: &str, done: chrono::NaiveDate, until: Option<chrono::NaiveDate>) -> Value {
    let mut p = json!({"program_name": program, "source": format!("test:{}:{done}:{until:?}", emp["id"].as_str().unwrap()), "completed_on": done.to_string()});
    if let Some(u) = until {
        p["valid_until"] = json!(u.to_string());
    }
    let key = p["source"].as_str().unwrap().to_string();
    t.k.invoke(&t.admin, record_training(emp, p).key(key)).await.expect("recorded").result
}

fn days_from(t: &T, n: i64) -> chrono::NaiveDate {
    t.admin.today() + chrono::Duration::days(n)
}

async fn compliance(t: &T, ctx: &Ctx, params: &[(&str, &str)]) -> Value {
    t.report(ctx, "training_compliance", params).await.unwrap_or_else(|e| panic!("training_compliance: {}", describe(&e)))
}

fn statuses(report: &Value) -> Vec<(String, String)> {
    report["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["employee_name"].as_str().unwrap_or_default().to_string(), r["status"].as_str().unwrap_or_default().to_string()))
        .collect()
}

#[test]
fn training_compliance_lists_missing_expired_expiring_and_valid() {
    run(async {
        let t = T::new("hrtc1").await;
        let (a, b, c, d) =
            (t.employee("Anu", json!({})).await, t.employee("Bea", json!({})).await, t.employee("Cal", json!({})).await, t.employee("Dev", json!({})).await);
        t.ins(&t.admin, "TrainingProgram", json!({"program_name": "Fire safety", "company": t.c(), "mandatory": true})).await;
        let _ = a;
        held(&t, &b, "Fire safety", days_from(&t, -400), Some(days_from(&t, -30))).await;
        held(&t, &c, "Fire safety", days_from(&t, -355), Some(days_from(&t, 10))).await;
        held(&t, &d, "Fire safety", days_from(&t, -1), Some(days_from(&t, 365))).await;
        let r = compliance(&t, &t.admin, &[]).await;
        let mut got = statuses(&r);
        got.sort();
        let want: Vec<(String, String)> = [("Anu Test", "Missing"), ("Bea Test", "Expired"), ("Cal Test", "Expiring"), ("Dev Test", "Valid")]
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        assert_eq!(got, want);
        assert_eq!(
            (r["meta"]["missing"].clone(), r["meta"]["expired"].clone(), r["meta"]["expiring"].clone(), r["meta"]["valid"].clone()),
            (json!(1), json!(1), json!(1), json!(1))
        );
        assert_eq!(statuses(&compliance(&t, &t.admin, &[("status", "Missing")]).await), [("Anu Test".to_string(), "Missing".to_string())]);
    });
}

#[test]
fn required_for_narrows_who_must_hold_it() {
    run(async {
        let t = T::new("hrtc2").await;
        let ops = t.ins(&t.admin, "Department", json!({"department_name": "Operations", "company": t.c()})).await;
        let sales = t.ins(&t.admin, "Department", json!({"department_name": "Sales", "company": t.c()})).await;
        let driver = t.ins(&t.admin, "Designation", json!({"designation_name": "Driver"})).await;
        t.employee("Ops", json!({"department": ops["id"]})).await;
        t.employee("Seller", json!({"department": sales["id"]})).await;
        t.employee("Driver", json!({"department": sales["id"], "designation": driver["id"]})).await;
        let p = t
            .ins(
                &t.admin,
                "TrainingProgram",
                json!({"program_name": "Forklift", "company": t.c(), "mandatory": true, "required_for": [{"department": ops["id"]}]}),
            )
            .await;
        let names = |r: &Value| -> Vec<String> { statuses(r).into_iter().map(|(n, _)| n).collect() };
        assert_eq!(names(&compliance(&t, &t.admin, &[]).await), ["Ops Test"]);
        t.k.update(&t.admin, "TrainingProgram", uid(&p), obj(json!({"required_for": [{"department": ops["id"]}, {"designation": driver["id"]}]})), None)
            .await
            .expect("a second line");
        assert_eq!(names(&compliance(&t, &t.admin, &[]).await), ["Driver Test", "Ops Test"]);
        refused(t.k.update(&t.admin, "TrainingProgram", uid(&p), obj(json!({"required_for": [{}]})), None).await, "say who");
        let other = t
            .ins(
                &t.admin,
                "Company",
                json!({"company_name": "Other Co", "abbr": "OTH", "default_currency": t.get("Company", t.company).await["default_currency"]}),
            )
            .await;
        let theirs = t.ins(&t.admin, "Department", json!({"department_name": "Theirs", "company": other["id"]})).await;
        refused(t.k.update(&t.admin, "TrainingProgram", uid(&p), obj(json!({"required_for": [{"department": theirs["id"]}]})), None).await, "another company");
    });
}

#[test]
fn a_program_that_is_not_mandatory_is_not_in_the_report() {
    run(async {
        let t = T::new("hrtc3").await;
        t.employee("Anu", json!({})).await;
        t.ins(&t.admin, "TrainingProgram", json!({"program_name": "Excel", "company": t.c()})).await;
        assert!(statuses(&compliance(&t, &t.admin, &[]).await).is_empty());
    });
}

#[test]
fn an_employee_sees_only_their_own_compliance() {
    run(async {
        let t = T::new("hrtc4").await;
        let me = t.user("anu@hrtc4.test", &["Employee"]).await;
        let nobody = t.user("nobody@hrtc4.test", &["Leave Approver"]).await;
        t.employee("Anu", json!({"user": "anu@hrtc4.test"})).await;
        t.employee("Bea", json!({})).await;
        t.ins(&t.admin, "TrainingProgram", json!({"program_name": "Fire safety", "company": t.c(), "mandatory": true})).await;
        assert_eq!(statuses(&compliance(&t, &me, &[]).await), [("Anu Test".to_string(), "Missing".to_string())]);
        assert!(t.report(&nobody, "training_compliance", &[]).await.is_err(), "no read on training records, no report");
    });
}

#[test]
fn only_hr_managers_say_what_is_mandatory() {
    run(async {
        let t = T::new("hrtc5").await;
        let hu = t.user("hu@hrtc5.test", &["HR User"]).await;
        let p = t.ins(&t.admin, "TrainingProgram", json!({"program_name": "Excel", "company": t.c()})).await;
        assert!(t.k.update(&hu, "TrainingProgram", uid(&p), obj(json!({"mandatory": true})), None).await.is_err());
        assert_eq!(t.get("TrainingProgram", uid(&p)).await["mandatory"], json!(false));
    });
}

#[test]
fn a_lapsing_training_is_warned_about_once() {
    run(async {
        let t = T::new("hrtc6").await;
        t.user("hr@hrtc6.test", &["HR Manager"]).await;
        t.user("anu@hrtc6.test", &["Employee"]).await;
        let anu = t.employee("Anu", json!({"user": "anu@hrtc6.test"})).await;
        t.ins(&t.admin, "TrainingProgram", json!({"program_name": "Fire safety", "company": t.c(), "mandatory": true})).await;
        let r = held(&t, &anu, "Fire safety", days_from(&t, -355), Some(days_from(&t, 10))).await;
        ferrum_app_hr::upkeep(&t.k, t.tenant).await.unwrap();
        assert_eq!(sends(&t, "hr.training_expiring").await, 2, "Anu and the HR manager");
        ferrum_app_hr::upkeep(&t.k, t.tenant).await.unwrap();
        assert_eq!(sends(&t, "hr.training_expiring").await, 2, "once");
        assert_eq!(t.get("TrainingRecord", as_id(&r["training_record"])).await["expiry_warned_on"], json!(t.admin.today().to_string()));
    });
}

#[test]
fn a_training_taken_again_is_not_warned_about() {
    run(async {
        let t = T::new("hrtc7").await;
        t.user("anu@hrtc7.test", &["Employee"]).await;
        let anu = t.employee("Anu", json!({"user": "anu@hrtc7.test"})).await;
        t.ins(&t.admin, "TrainingProgram", json!({"program_name": "Fire safety", "company": t.c(), "mandatory": true})).await;
        held(&t, &anu, "Fire safety", days_from(&t, -355), Some(days_from(&t, 10))).await;
        held(&t, &anu, "Fire safety", days_from(&t, -1), Some(days_from(&t, 365))).await;
        ferrum_app_hr::upkeep(&t.k, t.tenant).await.unwrap();
        assert_eq!(sends(&t, "hr.training_expiring").await, 0);
    });
}

#[test]
fn a_training_that_lapsed_before_is_not_announced() {
    run(async {
        let t = T::new("hrtc8").await;
        t.user("anu@hrtc8.test", &["Employee"]).await;
        let anu = t.employee("Anu", json!({"user": "anu@hrtc8.test"})).await;
        t.ins(&t.admin, "TrainingProgram", json!({"program_name": "Fire safety", "company": t.c(), "mandatory": true})).await;
        let r = held(&t, &anu, "Fire safety", days_from(&t, -400), Some(days_from(&t, -30))).await;
        ferrum_app_hr::upkeep(&t.k, t.tenant).await.unwrap();
        assert_eq!(sends(&t, "hr.training_expiring").await, 0);
        assert!(t.get("TrainingRecord", as_id(&r["training_record"])).await["expiry_warned_on"].is_null());
    });
}

#[test]
fn an_optional_training_warns_only_its_holder() {
    run(async {
        let t = T::new("hrtc9").await;
        t.user("hr@hrtc9.test", &["HR Manager"]).await;
        t.user("anu@hrtc9.test", &["Employee"]).await;
        let anu = t.employee("Anu", json!({"user": "anu@hrtc9.test"})).await;
        held(&t, &anu, "Excel", days_from(&t, -355), Some(days_from(&t, 10))).await;
        ferrum_app_hr::upkeep(&t.k, t.tenant).await.unwrap();
        assert_eq!(sends(&t, "hr.training_expiring").await, 1);
    });
}

// ───────────── skills and the matrix (hr-4) ─────────────

struct Skills {
    t: T,
    asha: Doc,
    welding: Doc,
}

impl Skills {
    /// Welding and First aid; Fitter needs Welding 3 and First aid 1; Asha (Fitter) holds Welding 2, Ravi (Fitter)
    /// Welding 4 and Forklift 2.
    async fn new(slug: &str) -> Skills {
        let t = T::new(slug).await;
        let sk = |name: &str| t.ins(&t.admin, "Skill", json!({"skill_name": name}));
        let (welding, aid, forklift) = (sk("Welding").await, sk("First aid").await, sk("Forklift").await);
        let fitter = t
            .ins(
                &t.admin,
                "Designation",
                json!({"designation_name": "Fitter", "required_skills": [{"skill": welding["id"], "level": 3}, {"skill": aid["id"], "level": 1}]}),
            )
            .await;
        let asha = t.employee("Asha", json!({"designation": fitter["id"], "skills": [{"skill": welding["id"], "level": 2}]})).await;
        t.employee("Ravi", json!({"designation": fitter["id"], "skills": [{"skill": welding["id"], "level": 4}, {"skill": forklift["id"], "level": 2}]})).await;
        Skills { t, asha, welding }
    }
}

fn matrix_rows(r: &Value) -> Vec<(String, String, Value, Value, i64)> {
    r["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| {
            (
                x["employee_name"].as_str().unwrap().to_string(),
                x["skill"].as_str().unwrap().to_string(),
                x["required_level"].clone(),
                x["held_level"].clone(),
                x["gap"].as_i64().unwrap(),
            )
        })
        .collect()
}

#[test]
fn the_skills_matrix_shows_needed_against_held() {
    run(async {
        let s = Skills::new("hrsk1").await;
        let r = s.t.report(&s.t.admin, "skills_matrix", &[]).await.expect("matrix");
        let row = |e: &str, k: &str, req: Value, held: Value, gap: i64| (format!("{e} Test"), k.to_string(), req, held, gap);
        assert_eq!(
            matrix_rows(&r),
            [
                row("Asha", "First aid", json!(1), Value::Null, 1),
                row("Asha", "Welding", json!(3), json!(2), 1),
                row("Ravi", "First aid", json!(1), Value::Null, 1),
                row("Ravi", "Forklift", Value::Null, json!(2), 0),
                row("Ravi", "Welding", json!(3), json!(4), 0),
            ]
        );
        let gaps = s.t.report(&s.t.admin, "skills_matrix", &[("show", "Gaps only")]).await.expect("gaps");
        assert_eq!((gaps["rows"].as_array().unwrap().len(), gaps["meta"]["gaps"].clone(), gaps["meta"]["people"].clone()), (3, json!(3), json!(2)));
    });
}

#[test]
fn a_skill_is_on_a_list_once() {
    run(async {
        let s = Skills::new("hrsk2").await;
        let twice = json!([{"skill": s.welding["id"], "level": 2}, {"skill": s.welding["id"], "level": 3}]);
        refused(s.t.k.update(&s.t.admin, "Employee", uid(&s.asha), obj(json!({"skills": twice.clone()})), None).await, "twice");
        refused(s.t.try_ins(&s.t.admin, "Designation", json!({"designation_name": "Welder", "required_skills": twice})).await, "twice");
    });
}

#[test]
fn an_employee_cannot_grade_their_own_skills() {
    run(async {
        let s = Skills::new("hrsk3").await;
        let me = s.t.user("asha@hrsk3.test", &["Employee"]).await;
        s.t.k.update(&s.t.admin, "Employee", uid(&s.asha), obj(json!({"user": "asha@hrsk3.test"})), None).await.expect("sign-in");
        let r = s.t.k.update(&me, "Employee", uid(&s.asha), obj(json!({"skills": [{"skill": s.welding["id"], "level": 5}]})), None).await;
        assert!(r.is_err(), "{r:?}");
        assert_eq!(s.t.get("Employee", uid(&s.asha)).await["skills"][0]["level"], json!(2));
    });
}

#[test]
fn an_employee_sees_only_their_own_skills_rows() {
    run(async {
        let s = Skills::new("hrsk4").await;
        let me = s.t.user("asha@hrsk4.test", &["Employee"]).await;
        s.t.k.update(&s.t.admin, "Employee", uid(&s.asha), obj(json!({"user": "asha@hrsk4.test"})), None).await.expect("sign-in");
        let r = s.t.report(&me, "skills_matrix", &[]).await.expect("own matrix");
        assert!(matrix_rows(&r).iter().all(|x| x.0 == "Asha Test"), "{r}");
        assert_eq!(matrix_rows(&r).len(), 2);
    });
}

#[test]
fn a_level_is_one_to_five() {
    run(async {
        let s = Skills::new("hrsk5").await;
        for level in [0, 6] {
            let r = s.t.k.update(&s.t.admin, "Employee", uid(&s.asha), obj(json!({"skills": [{"skill": s.welding["id"], "level": level}]})), None).await;
            assert!(r.is_err(), "level {level}: {r:?}");
        }
    });
}

// ───────────── appraisal cycles in stages (hr-5) ─────────────

/// A workspace with an HR manager, Asha (reports to Maya), Maya and Omar (managers with the Employee role), a
/// 60/40 template and a cycle not yet started.
struct Review {
    t: T,
    hr: Ctx,
    asha: Ctx,
    maya: Ctx,
    omar: Ctx,
    asha_emp: Doc,
    tpl: Doc,
    cycle: Doc,
}

impl Review {
    async fn new(slug: &str) -> Review {
        let t = T::new(slug).await;
        let hr = t.user(&format!("hr@{slug}.test"), &["HR Manager"]).await;
        let asha = t.user(&format!("asha@{slug}.test"), &["Employee"]).await;
        let maya = t.user(&format!("maya@{slug}.test"), &["Employee"]).await;
        let omar = t.user(&format!("omar@{slug}.test"), &["Employee"]).await;
        let maya_emp = t.employee("Maya", json!({"user": format!("maya@{slug}.test")})).await;
        t.employee("Omar", json!({"user": format!("omar@{slug}.test")})).await;
        let asha_emp = t.employee("Asha", json!({"user": format!("asha@{slug}.test"), "reports_to": maya_emp["id"]})).await;
        let tpl = t
            .ins(
                &hr,
                "AppraisalTemplate",
                json!({"template_title": "Core", "goals": [{"kra": "Delivery", "per_weightage": "60"}, {"kra": "Quality", "per_weightage": "40"}]}),
            )
            .await;
        let cycle =
            t.ins(&hr, "AppraisalCycle", json!({"cycle_name": "H2 2026", "company": t.c(), "start_date": "2026-10-01", "end_date": "2027-03-31"})).await;
        Review { t, hr, asha, maya, omar, asha_emp, tpl, cycle }
    }

    async fn start(&self) -> Value {
        self.t.act(&self.hr, "AppraisalCycle", uid(&self.cycle), "start", json!({"appraisal_template": self.tpl["id"]})).await
    }

    async fn ashas(&self) -> Doc {
        let found = self.t.one("Appraisal", json!({"employee": self.asha_emp["id"], "appraisal_cycle": self.cycle["id"]})).await;
        self.t.get("Appraisal", uid(&found)).await
    }

    /// Asha's goals with `field` set to the scores given, in order.
    fn scores(ap: &Doc, field: &str, scores: &[&str]) -> Value {
        let mut goals = ap["goals"].as_array().unwrap().clone();
        for (g, v) in goals.iter_mut().zip(scores) {
            g[field] = json!(v);
        }
        json!({"goals": goals})
    }

    async fn save(&self, who: &Ctx, ap: &Doc, patch: Value) -> ferrum_kernel::Result<Doc> {
        self.t.k.update(who, "Appraisal", uid(ap), obj(patch), None).await
    }

    async fn act(&self, who: &Ctx, ap: &Doc, action: &str, params: Value) -> ferrum_kernel::Result<Value> {
        self.t.k.run_action(who, "Appraisal", uid(ap), action, params).await
    }

    /// Asha scores herself and sends it on; Maya scores and sends it for sign-off.
    async fn to_sign_off(&self) -> Doc {
        let ap = self.ashas().await;
        self.save(&self.asha, &ap, Review::scores(&ap, "self_score", &["5", "4"])).await.expect("self scores");
        self.act(&self.asha, &ap, "submit_self_review", json!({})).await.expect("sent on");
        let ap = self.ashas().await;
        self.save(&self.maya, &ap, Review::scores(&ap, "manager_score", &["4", "3"])).await.expect("manager scores");
        self.act(&self.maya, &ap, "complete_manager_review", json!({})).await.expect("for sign-off");
        self.ashas().await
    }
}

#[test]
fn starting_a_cycle_makes_an_appraisal_for_everyone_once() {
    run(async {
        let r = Review::new("hrap1").await;
        let out = r.start().await;
        assert_eq!((out["status"].clone(), out["created"].clone(), out["remaining"].clone()), (json!("In Progress"), json!(3), json!(0)));
        assert_eq!(r.t.get("AppraisalCycle", uid(&r.cycle)).await["status"], json!("In Progress"));
        let ap = r.ashas().await;
        assert_eq!((ap["stage"].clone(), ap["reviewer"].clone(), ap["goals"].as_array().unwrap().len()), (json!("Self Review"), json!("maya@hrap1.test"), 2));
        assert!(r.t.k.run_action(&r.hr, "AppraisalCycle", uid(&r.cycle), "start", json!({})).await.is_err(), "started once");
        let again = r.t.act(&r.hr, "AppraisalCycle", uid(&r.cycle), "create_appraisals", json!({})).await;
        assert_eq!((again["created"].clone(), again["skipped"].clone()), (json!(0), json!(3)));
        r.t.employee("Newcomer", json!({})).await;
        assert_eq!(r.t.act(&r.hr, "AppraisalCycle", uid(&r.cycle), "create_appraisals", json!({})).await["created"], json!(1));
        assert_eq!(sends(&r.t, "hr.appraisal_opened").await, 3, "everyone with a sign-in is told");
    });
}

#[test]
fn an_appraisal_needs_a_started_cycle() {
    run(async {
        let r = Review::new("hrap2").await;
        refused(r.t.try_ins(&r.hr, "Appraisal", json!({"employee": r.asha_emp["id"], "appraisal_cycle": r.cycle["id"]})).await, "start the cycle first");
    });
}

#[test]
fn two_appraisals_for_one_person_in_a_cycle_are_refused_by_the_database() {
    run(async {
        let r = Review::new("hrap3").await;
        let other = r.t.employee("Solo", json!({})).await;
        r.t.act(&r.hr, "AppraisalCycle", uid(&r.cycle), "start", json!({"department": Value::Null})).await;
        let ap = r.t.one("Appraisal", json!({"employee": other["id"], "appraisal_cycle": r.cycle["id"]})).await;
        r.t.k.delete(&r.hr, "Appraisal", uid(&ap), None).await.expect("deleted");
        let v = json!({"employee": other["id"], "appraisal_cycle": r.cycle["id"]});
        let (a, b) = tokio::join!(r.t.try_ins(&r.hr, "Appraisal", v.clone()), r.t.try_ins(&r.hr, "Appraisal", v));
        assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1, "{a:?} {b:?}");
    });
}

#[test]
fn the_employee_scores_only_at_self_review() {
    run(async {
        let r = Review::new("hrap4").await;
        r.start().await;
        let ap = r.ashas().await;
        refused(r.act(&r.asha, &ap, "submit_self_review", json!({})).await, "score every goal");
        r.save(&r.asha, &ap, Review::scores(&ap, "self_score", &["5", "4"])).await.expect("self scores");
        assert_eq!(r.act(&r.asha, &ap, "submit_self_review", json!({})).await.expect("sent on")["stage"], json!("Manager Review"));
        assert_eq!(sends(&r.t, "hr.appraisal_to_review").await, 1, "Maya is told");
        let ap = r.ashas().await;
        refused(r.save(&r.asha, &ap, Review::scores(&ap, "self_score", &["3", "3"])).await, "not your turn");
    });
}

#[test]
fn an_employee_cannot_write_their_own_manager_score() {
    run(async {
        let r = Review::new("hrap5").await;
        r.start().await;
        let ap = r.ashas().await;
        refused(r.save(&r.asha, &ap, Review::scores(&ap, "manager_score", &["5", "5"])).await, "not your turn");
        let mut goals = ap["goals"].as_array().unwrap().clone();
        goals[0]["per_weightage"] = json!("70");
        goals[1]["per_weightage"] = json!("30");
        refused(r.save(&r.asha, &ap, json!({"goals": goals.clone()})).await, "not your turn");
        goals.push(json!({"kra": "Extra", "per_weightage": "0"}));
        assert!(r.save(&r.asha, &ap, json!({"goals": goals})).await.is_err(), "no goal added");
        r.save(&r.asha, &ap, Review::scores(&ap, "self_score", &["5", "4"])).await.expect("self scores");
        r.act(&r.asha, &ap, "submit_self_review", json!({})).await.expect("sent on");
        let ap = r.ashas().await;
        refused(r.save(&r.asha, &ap, Review::scores(&ap, "manager_score", &["5", "5"])).await, "not your turn");
    });
}

#[test]
fn the_manager_scores_only_their_reports_at_manager_review() {
    run(async {
        let r = Review::new("hrap6").await;
        r.start().await;
        let ap = r.ashas().await;
        refused(r.save(&r.maya, &ap, Review::scores(&ap, "manager_score", &["4", "3"])).await, "not your turn");
        r.save(&r.asha, &ap, Review::scores(&ap, "self_score", &["5", "4"])).await.expect("self scores");
        r.act(&r.asha, &ap, "submit_self_review", json!({})).await.expect("sent on");
        let ap = r.ashas().await;
        refused(r.save(&r.maya, &ap, Review::scores(&ap, "self_score", &["1", "1"])).await, "not your turn");
        let mut patch = Review::scores(&ap, "manager_score", &["4", "3"]);
        patch["remarks"] = json!("Solid half");
        r.save(&r.maya, &ap, patch).await.expect("manager scores and remarks");
        assert_eq!(r.act(&r.maya, &ap, "complete_manager_review", json!({})).await.expect("for sign-off")["stage"], json!("Sign-off"));
        assert_eq!(sends(&r.t, "hr.appraisal_to_sign_off").await, 1);
    });
}

#[test]
fn another_manager_cannot_reach_the_appraisal() {
    run(async {
        let r = Review::new("hrap7").await;
        r.start().await;
        let ap = r.ashas().await;
        r.save(&r.asha, &ap, Review::scores(&ap, "self_score", &["5", "4"])).await.expect("self scores");
        r.act(&r.asha, &ap, "submit_self_review", json!({})).await.expect("sent on");
        assert!(r.t.k.get(&r.omar, "Appraisal", uid(&ap), false).await.is_err(), "Omar cannot read it");
        assert!(r.save(&r.omar, &ap, Review::scores(&ap, "manager_score", &["1", "1"])).await.is_err(), "nor score it");
        assert!(r.act(&r.omar, &ap, "complete_manager_review", json!({})).await.is_err());
    });
}

#[test]
fn sign_off_needs_the_managers_scores() {
    run(async {
        let r = Review::new("hrap8").await;
        r.start().await;
        let ap = r.ashas().await;
        r.save(&r.asha, &ap, Review::scores(&ap, "self_score", &["5", "4"])).await.expect("self scores");
        r.act(&r.asha, &ap, "submit_self_review", json!({})).await.expect("sent on");
        refused(r.t.k.submit(&r.hr, "Appraisal", uid(&ap), None).await, "manager's scores come first");
        let ap = r.to_sign_off_from_manager().await;
        let done = r.t.submit(&r.hr, "Appraisal", uid(&ap)).await;
        assert_eq!(dec(&done["final_score"]), n("3.6"));
        assert_eq!(r.ashas().await["stage"], json!("Done"));
        assert_eq!(sends(&r.t, "hr.appraisal_done").await, 1);
    });
}

impl Review {
    /// From Manager Review: Maya scores and sends it for sign-off.
    async fn to_sign_off_from_manager(&self) -> Doc {
        let ap = self.ashas().await;
        self.save(&self.maya, &ap, Review::scores(&ap, "manager_score", &["4", "3"])).await.expect("manager scores");
        self.act(&self.maya, &ap, "complete_manager_review", json!({})).await.expect("for sign-off");
        self.ashas().await
    }
}

#[test]
fn sent_back_goes_one_stage_back_with_the_reason() {
    run(async {
        let r = Review::new("hrap9").await;
        r.start().await;
        let ap = r.ashas().await;
        r.save(&r.asha, &ap, Review::scores(&ap, "self_score", &["5", "4"])).await.expect("self scores");
        r.act(&r.asha, &ap, "submit_self_review", json!({})).await.expect("sent on");
        let ap = r.ashas().await;
        assert_eq!(r.act(&r.maya, &ap, "send_back", json!({"note": "Add your evidence"})).await.expect("sent back")["stage"], json!("Self Review"));
        assert_eq!(sends(&r.t, "hr.appraisal_sent_back").await, 1, "Asha is told why");
        let ap = r.ashas().await;
        r.save(&r.asha, &ap, Review::scores(&ap, "self_score", &["4", "4"])).await.expect("Asha edits again");
        r.act(&r.asha, &ap, "submit_self_review", json!({})).await.expect("sent on again");
        let ap = r.to_sign_off_from_manager().await;
        refused(r.act(&r.maya, &ap, "send_back", json!({"note": "Oops"})).await, "not yours to send back");
        assert_eq!(r.act(&r.hr, &ap, "send_back", json!({"note": "Recheck quality"})).await.expect("HR sends back")["stage"], json!("Manager Review"));
    });
}

#[test]
fn a_cycle_closes_only_when_everything_is_signed_off() {
    run(async {
        let r = Review::new("hrap10").await;
        r.start().await;
        let close = || r.t.k.run_action(&r.hr, "AppraisalCycle", uid(&r.cycle), "close", json!({}));
        refused(close().await, "3 appraisals are not signed off");
        let ap = r.to_sign_off().await;
        r.t.submit(&r.hr, "Appraisal", uid(&ap)).await;
        for other in r.t.list(&r.t.admin, "Appraisal", json!({"appraisal_cycle": r.cycle["id"], "docstatus": 0})).await {
            r.t.k.delete(&r.hr, "Appraisal", uid(&other), None).await.expect("drafts deleted");
        }
        assert_eq!(close().await.expect("closed")["status"], json!("Completed"));
        refused(r.t.try_ins(&r.hr, "Appraisal", json!({"employee": r.asha_emp["id"], "appraisal_cycle": r.cycle["id"]})).await, "completed");
        r.t.k.cancel(&r.hr, "Appraisal", uid(&ap), None).await.expect("a cancel still works");
    });
}

#[test]
fn only_an_hr_manager_starts_and_closes() {
    run(async {
        let r = Review::new("hrap11").await;
        let hu = r.t.user("hu@hrap11.test", &["HR User"]).await;
        for who in [&hu, &r.asha] {
            assert!(r.t.k.run_action(who, "AppraisalCycle", uid(&r.cycle), "start", json!({})).await.is_err());
        }
        r.start().await;
        for who in [&hu, &r.asha] {
            assert!(r.t.k.run_action(who, "AppraisalCycle", uid(&r.cycle), "close", json!({})).await.is_err());
        }
    });
}

#[test]
fn appraisals_from_before_stages_keep_working() {
    run(async {
        let r = Review::new("hrap12").await;
        r.start().await;
        let ap = r.ashas().await;
        // As an older release left it: no stage.
        let mut tx = r.t.k.db.tenant_tx(r.t.tenant).await.unwrap();
        sqlx::query("update e_appraisal set stage = null where tenant_id = $1 and id = $2").bind(r.t.tenant).bind(uid(&ap)).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let ap = r.ashas().await;
        r.save(&r.maya, &ap, Review::scores(&ap, "manager_score", &["4", "3"])).await.expect("a manager scores a draft from before stages");
        assert_eq!(r.act(&r.maya, &ap, "complete_manager_review", json!({})).await.expect("for sign-off")["stage"], json!("Sign-off"));
    });
}

#[test]
fn an_objective_is_one_goal_of_the_appraisal() {
    run(async {
        let r = Review::new("hrsg1").await;
        r.start().await;
        let ap = r.ashas().await;
        let set = |note: &str, key: &str| {
            ferrum_kernel::capability::Invocation::new(
                "hr.appraisal.set_goal",
                json!({"id": ap["id"], "params": {"title": "Ship the mobile app", "reference_entity": "Objective", "reference_id": "obj-1", "note": note}}),
            )
            .key(key)
        };
        let first = r.t.k.invoke(&r.hr, set("40%", "g1")).await.expect("set");
        assert_eq!(first.result["created"], json!(true));
        let again = r.t.k.invoke(&r.hr, set("70%", "g2")).await.expect("updated");
        assert_eq!((again.result["created"].clone(), again.result["goal"].clone()), (json!(false), first.result["goal"].clone()), "one goal per reference");
        let goals = r.ashas().await["goals"].as_array().unwrap().clone();
        assert_eq!(goals.len(), 3, "the template's two and the objective");
        let g = goals.iter().find(|g| g["reference_id"] == json!("obj-1")).unwrap();
        assert_eq!((g["kra"].clone(), g["note"].clone(), dec(&g["per_weightage"])), (json!("Ship the mobile app"), json!("70%"), Decimal::ZERO));
        assert_eq!(r.t.k.invoke(&r.asha, set("90%", "g3")).await.map_err(|e| e.code()).unwrap_err(), "forbidden", "not the employee's own goals");
    });
}

// ───────────── rosters and shift swaps (hr-6) ─────────────

/// Day and Night shifts; Operations with Asha, Ravi (both with sign-ins, reporting to Maya, a Leave Approver), Kiran
/// and Lee; an HR manager and a planner (HR User).
struct Rota {
    t: T,
    hr: Ctx,
    planner: Ctx,
    asha: Ctx,
    ravi: Ctx,
    maya: Ctx,
    day: Doc,
    night: Doc,
    ops: Doc,
    asha_emp: Doc,
    ravi_emp: Doc,
}

impl Rota {
    async fn new(slug: &str) -> Rota {
        let t = T::new(slug).await;
        let u = |n: &str| format!("{n}@{slug}.test");
        let hr = t.user(&u("hr"), &["HR Manager"]).await;
        let planner = t.user(&u("planner"), &["HR User"]).await;
        let asha = t.user(&u("asha"), &["Employee"]).await;
        let ravi = t.user(&u("ravi"), &["Employee"]).await;
        let maya = t.user(&u("maya"), &["Employee", "Leave Approver"]).await;
        let shift = |n: &str, a: &str, b: &str| t.ins(&t.admin, "ShiftType", json!({"shift_name": n, "start_time": a, "end_time": b}));
        let (day, night) = (shift("Day", "09:00", "17:00").await, shift("Night", "21:00", "05:00").await);
        let ops = t.ins(&t.admin, "Department", json!({"department_name": "Operations", "company": t.c()})).await;
        let maya_emp = t.employee("Maya", json!({"user": u("maya")})).await;
        let asha_emp = t.employee("Asha", json!({"user": u("asha"), "department": ops["id"], "reports_to": maya_emp["id"]})).await;
        let ravi_emp = t.employee("Ravi", json!({"user": u("ravi"), "department": ops["id"], "reports_to": maya_emp["id"]})).await;
        t.employee("Kiran", json!({"department": ops["id"]})).await;
        t.employee("Lee", json!({"department": ops["id"], "default_shift": day["id"]})).await;
        Rota { t, hr, planner, asha, ravi, maya, day, night, ops, asha_emp, ravi_emp }
    }

    fn on(&self, n: i64) -> String {
        days_from(&self.t, n).to_string()
    }

    async fn roster(&self, from: i64, to: i64) -> Doc {
        self.t
            .ins(
                &self.planner,
                "ShiftRoster",
                json!({"title": "Next week", "company": self.t.c(), "department": self.ops["id"], "from_date": self.on(from), "to_date": self.on(to)}),
            )
            .await
    }

    async fn fill(&self, roster: &Doc, params: Value) -> ferrum_kernel::Result<Value> {
        self.t.k.run_action(&self.planner, "ShiftRoster", uid(roster), "fill", params).await
    }

    async fn publish(&self, roster: &Doc) -> ferrum_kernel::Result<Value> {
        self.t.k.run_action(&self.hr, "ShiftRoster", uid(roster), "publish", json!({})).await
    }

    /// A submitted assignment of `shift` over days `from..=to` from today.
    async fn assign(&self, emp: &Doc, shift: &Doc, from: i64, to: i64) -> Doc {
        self.t
            .ins_submit(
                &self.hr,
                "ShiftAssignment",
                json!({"employee": emp["id"], "shift_type": shift["id"], "start_date": self.on(from), "end_date": self.on(to)}),
            )
            .await
    }

    async fn shift_of(&self, emp: &Doc, n: i64) -> Option<String> {
        let mut tx = self.t.k.db.tenant_tx(self.t.tenant).await.unwrap();
        let s: Option<Uuid> = sqlx::query_scalar(
            "select shift_type from e_shift_assignment where tenant_id = $1 and employee = $2 and docstatus = 1 and start_date <= $3 \
             and (end_date is null or end_date >= $3) order by start_date desc limit 1",
        )
        .bind(self.t.tenant)
        .bind(uid(emp))
        .bind(days_from(&self.t, n))
        .fetch_optional(&mut *tx)
        .await
        .unwrap()
        .flatten();
        s.map(|s| if s == uid(&self.day) { "Day".to_string() } else { "Night".to_string() })
    }

    /// Asha (Day) asks Ravi (Night) to swap on day `n`, both inside longer assignments.
    async fn ask(&self, n: i64) -> Doc {
        self.assign(&self.asha_emp, &self.day, n - 3, n + 3).await;
        self.assign(&self.ravi_emp, &self.night, n - 3, n + 3).await;
        self.t
            .ins(&self.asha, "ShiftSwapRequest", json!({"employee": self.asha_emp["id"], "with_employee": self.ravi_emp["id"], "swap_date": self.on(n)}))
            .await
    }

    async fn swap_act(&self, who: &Ctx, req: &Doc, action: &str) -> ferrum_kernel::Result<Value> {
        self.t.k.run_action(who, "ShiftSwapRequest", uid(req), action, json!({})).await
    }

    async fn approve(&self, who: &Ctx, req: &Doc) -> ferrum_kernel::Result<Doc> {
        self.t.trans(who, "ShiftSwapRequest", uid(req), "Approve").await
    }
}

#[test]
fn two_overlapping_assignments_submitted_at_once_make_one() {
    run(async {
        let r = Rota::new("hrro1").await;
        for _ in 0..3 {
            let draft = |shift: &Doc| {
                r.t.ins(
                    &r.hr,
                    "ShiftAssignment",
                    json!({"employee": r.asha_emp["id"], "shift_type": shift["id"], "start_date": r.on(40), "end_date": r.on(45)}),
                )
            };
            let (a, b) = (draft(&r.day).await, draft(&r.night).await);
            let (x, y) = tokio::join!(r.t.k.submit(&r.hr, "ShiftAssignment", uid(&a), None), r.t.k.submit(&r.hr, "ShiftAssignment", uid(&b), None));
            assert_eq!(usize::from(x.is_ok()) + usize::from(y.is_ok()), 1, "{x:?} {y:?}");
            let loser = if x.is_err() { x.map(|_| ()) } else { y.map(|_| ()) };
            refused(loser, "overlaps");
            let won = if r.t.get("ShiftAssignment", uid(&a)).await["docstatus"] == json!(1) { a } else { b };
            r.t.k.cancel(&r.hr, "ShiftAssignment", uid(&won), None).await.expect("next round");
        }
    });
}

#[test]
fn fill_gives_everyone_a_draft_and_skips_those_who_have_one() {
    run(async {
        let r = Rota::new("hrro2").await;
        let ro = r.roster(7, 13).await;
        assert_eq!(r.fill(&ro, json!({"shift_type": r.day["id"]})).await.expect("filled"), json!({"created": 4, "skipped": 0}));
        assert_eq!(r.fill(&ro, json!({"shift_type": r.day["id"]})).await.expect("again"), json!({"created": 0, "skipped": 4}));
        let ro2 =
            r.t.ins(
                &r.planner,
                "ShiftRoster",
                json!({"title": "Later", "company": r.t.c(), "department": r.ops["id"], "from_date": r.on(20), "to_date": r.on(26)}),
            )
            .await;
        assert_eq!(r.fill(&ro2, json!({"shift_type": r.night["id"], "employee": r.asha_emp["id"]})).await.expect("one"), json!({"created": 1, "skipped": 0}));
        refused(r.fill(&ro2, json!({"shift_type": r.day["id"], "from_date": r.on(19)})).await, "from_date");
        let maya = r.t.one("Employee", json!({"first_name": "Maya"})).await;
        refused(r.fill(&ro2, json!({"shift_type": r.day["id"], "employee": maya["id"]})).await, "not one of this roster");
    });
}

#[test]
fn drafts_do_not_count_until_published() {
    run(async {
        let r = Rota::new("hrro3").await;
        let ro = r.roster(7, 9).await;
        r.fill(&ro, json!({"shift_type": r.night["id"]})).await.expect("filled");
        let lee = r.t.one("Employee", json!({"first_name": "Lee"})).await;
        let cell = |rep: &Value| rep["meta"]["cells"][format!("{}:{}", uid(&lee), r.on(8))].clone();
        let before = r.t.report(&r.hr, "shift_roster", &[("roster", &uid(&ro).to_string())]).await.expect("report");
        assert_eq!((cell(&before)["docstatus"].clone(), r.shift_of(&lee, 8).await), (json!(0), None), "a draft counts for nothing");
        r.publish(&ro).await.expect("published");
        let after = r.t.report(&r.hr, "shift_roster", &[("roster", &uid(&ro).to_string())]).await.expect("report");
        assert_eq!((cell(&after)["docstatus"].clone(), r.shift_of(&lee, 8).await), (json!(1), Some("Night".to_string())));
    });
}

#[test]
fn publish_submits_the_drafts_and_tells_each_person_once() {
    run(async {
        let r = Rota::new("hrro4").await;
        let ro = r.roster(7, 13).await;
        r.fill(&ro, json!({"shift_type": r.day["id"]})).await.expect("filled");
        assert_eq!(r.publish(&ro).await.expect("published"), json!({"published": 4, "remaining": 0}));
        assert_eq!(r.t.get("ShiftRoster", uid(&ro)).await["status"], json!("Published"));
        assert_eq!(sends(&r.t, "hr.roster_published").await, 2, "Asha and Ravi have sign-ins");
        refused(r.publish(&ro).await, "nothing to publish");
        assert_eq!(sends(&r.t, "hr.roster_published").await, 2);
        let refused_planner = r.t.k.run_action(&r.asha, "ShiftRoster", uid(&ro), "publish", json!({})).await;
        assert!(refused_planner.is_err());
    });
}

#[test]
fn a_publish_that_meets_an_overlap_publishes_nothing() {
    run(async {
        let r = Rota::new("hrro5").await;
        let ro = r.roster(7, 13).await;
        r.fill(&ro, json!({"shift_type": r.day["id"]})).await.expect("filled");
        // Made elsewhere after the fill, over the same days: it is submitted, the roster's draft is not.
        r.assign(&r.ravi_emp, &r.night, 9, 9).await;
        refused(r.publish(&ro).await, "Ravi Test");
        assert!(r.t.list(&r.t.admin, "ShiftAssignment", json!({"roster": ro["id"], "docstatus": 1})).await.is_empty(), "nothing published");
    });
}

#[test]
fn the_roster_report_shows_people_by_days() {
    run(async {
        let r = Rota::new("hrro6").await;
        let ro = r.roster(7, 13).await;
        r.fill(&ro, json!({"shift_type": r.day["id"]})).await.expect("filled");
        let on = uid(&ro).to_string();
        // Asha on approved leave on the 8th day.
        let mut tx = r.t.k.db.tenant_tx(r.t.tenant).await.unwrap();
        sqlx::query("insert into e_leave_application (tenant_id, id, employee, from_date, to_date, status, docstatus, company) values ($1, $2, $3, $4, $4, 'Approved', 1, $5)")
            .bind(r.t.tenant)
            .bind(Uuid::now_v7())
            .bind(uid(&r.asha_emp))
            .bind(days_from(&r.t, 8))
            .bind(r.t.company)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let rep = r.t.report(&r.hr, "shift_roster", &[("roster", &on)]).await.expect("report");
        assert_eq!(rep["meta"]["days"].as_array().unwrap().len(), 7);
        assert_eq!(rep["rows"].as_array().unwrap().len(), 4);
        let cell = |e: &Doc, n: i64| rep["meta"]["cells"][format!("{}:{}", uid(e), r.on(n))].clone();
        // A weekly off (the company's list) is in every week.
        use chrono::Datelike;
        let sat = (7..=13).find(|n| days_from(&r.t, *n).weekday() == chrono::Weekday::Sat).unwrap();
        assert_eq!(cell(&r.asha_emp, sat)["holiday"], json!(true));
        assert_eq!(cell(&r.asha_emp, 8)["leave"], json!(true));
        let asha_row = rep["rows"].as_array().unwrap().iter().find(|x| x["employee_id"] == r.asha_emp["id"]).unwrap().clone();
        assert_eq!(asha_row[format!("d{}", days_from(&r.t, 7).format("%Y%m%d"))], json!("Day (draft)"));
        let own = r.t.report(&r.asha, "shift_roster", &[("roster", &on)]).await.expect("own row");
        assert_eq!(own["rows"].as_array().unwrap().len(), 1);
    });
}

#[test]
fn a_swap_changes_both_shifts_together() {
    run(async {
        let r = Rota::new("hrro7").await;
        let req = r.ask(10).await;
        assert_eq!(sends(&r.t, "hr.shift_swap_asked").await, 1, "Ravi is asked");
        r.swap_act(&r.ravi, &req, "accept").await.expect("accepted");
        r.approve(&r.maya, &req).await.expect("approved");
        assert_eq!((r.shift_of(&r.asha_emp, 10).await, r.shift_of(&r.ravi_emp, 10).await), (Some("Night".into()), Some("Day".into())));
        for n in [9, 11] {
            assert_eq!((r.shift_of(&r.asha_emp, n).await, r.shift_of(&r.ravi_emp, n).await), (Some("Day".into()), Some("Night".into())), "day {n}");
        }
        assert_eq!(sends(&r.t, "hr.shift_swap_decided").await, 2, "both are told");
        assert_eq!(r.t.get("ShiftSwapRequest", uid(&req)).await["status"], json!("Approved"));
    });
}

#[test]
fn a_swap_needs_the_colleague_and_the_approver() {
    run(async {
        let r = Rota::new("hrro8").await;
        let req = r.ask(10).await;
        refused(r.approve(&r.maya, &req).await, "has not accepted");
        assert!(r.approve(&r.asha, &req).await.is_err(), "not her own");
        r.swap_act(&r.ravi, &req, "decline").await.expect("declined");
        refused(r.approve(&r.maya, &req).await, "has not accepted");
        let rejected = r.t.trans(&r.maya, "ShiftSwapRequest", uid(&req), "Reject").await.expect("rejected");
        assert_eq!(rejected["status"], json!("Rejected"));
        assert_eq!((r.shift_of(&r.asha_emp, 10).await, r.shift_of(&r.ravi_emp, 10).await), (Some("Day".into()), Some("Night".into())));
    });
}

#[test]
fn the_colleague_cannot_edit_or_delete_the_request() {
    run(async {
        let r = Rota::new("hrro9").await;
        let req = r.ask(10).await;
        assert!(r.t.k.update(&r.ravi, "ShiftSwapRequest", uid(&req), obj(json!({"reason": "mine now"})), None).await.is_err());
        assert!(r.t.k.delete(&r.ravi, "ShiftSwapRequest", uid(&req), None).await.is_err());
        let kiran = r.t.user("kiran@hrro9.test", &["Employee"]).await;
        assert!(r.swap_act(&kiran, &req, "accept").await.is_err());
        r.swap_act(&r.ravi, &req, "accept").await.expect("Ravi accepts");
    });
}

#[test]
fn an_employee_asks_only_for_themselves() {
    run(async {
        let r = Rota::new("hrro10").await;
        r.assign(&r.asha_emp, &r.day, 9, 11).await;
        r.assign(&r.ravi_emp, &r.night, 9, 11).await;
        let ask =
            r.t.try_ins(&r.asha, "ShiftSwapRequest", json!({"employee": r.ravi_emp["id"], "with_employee": r.asha_emp["id"], "swap_date": r.on(10)})).await;
        assert!(ask.is_err(), "{ask:?}");
    });
}

#[test]
fn a_swap_is_refused_when_the_shifts_changed() {
    run(async {
        let r = Rota::new("hrro11").await;
        let req = r.ask(10).await;
        r.swap_act(&r.ravi, &req, "accept").await.expect("accepted");
        for a in r.t.list(&r.t.admin, "ShiftAssignment", json!({"employee": r.ravi_emp["id"], "docstatus": 1})).await {
            r.t.k.cancel(&r.hr, "ShiftAssignment", uid(&a), None).await.expect("HR changes Ravi's shifts");
        }
        r.assign(&r.ravi_emp, &r.day, 10, 10).await;
        refused(r.approve(&r.maya, &req).await, "shifts changed since");
        assert_eq!(r.shift_of(&r.asha_emp, 10).await, Some("Day".into()), "nothing changed");
    });
}

#[test]
fn a_swap_is_refused_for_a_day_that_is_marked_or_past() {
    run(async {
        let r = Rota::new("hrro12").await;
        r.assign(&r.asha_emp, &r.day, -5, 5).await;
        r.assign(&r.ravi_emp, &r.night, -5, 5).await;
        let v = |n: i64| json!({"employee": r.asha_emp["id"], "with_employee": r.ravi_emp["id"], "swap_date": r.on(n)});
        refused(r.t.try_ins(&r.asha, "ShiftSwapRequest", v(-1)).await, "has passed");
        let mut tx = r.t.k.db.tenant_tx(r.t.tenant).await.unwrap();
        sqlx::query(
            "insert into e_attendance (tenant_id, id, employee, attendance_date, status, docstatus, company) values ($1, $2, $3, $4, 'Present', 1, $5)",
        )
        .bind(r.t.tenant)
        .bind(Uuid::now_v7())
        .bind(uid(&r.ravi_emp))
        .bind(days_from(&r.t, 0))
        .bind(r.t.company)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        refused(r.t.try_ins(&r.asha, "ShiftSwapRequest", v(0)).await, "already marked");
    });
}

#[test]
fn cancelling_an_approved_swap_puts_both_shifts_back() {
    run(async {
        let r = Rota::new("hrro13").await;
        let req = r.ask(10).await;
        r.swap_act(&r.ravi, &req, "accept").await.expect("accepted");
        r.approve(&r.maya, &req).await.expect("approved");
        r.t.trans(&r.maya, "ShiftSwapRequest", uid(&req), "Cancel").await.expect("cancelled");
        assert_eq!((r.shift_of(&r.asha_emp, 10).await, r.shift_of(&r.ravi_emp, 10).await), (Some("Day".into()), Some("Night".into())));
        assert_eq!(r.t.get("ShiftSwapRequest", uid(&req)).await["status"], json!("Cancelled"));
    });
}

#[test]
fn two_swaps_for_the_same_person_and_day() {
    run(async {
        let r = Rota::new("hrro14").await;
        r.ask(10).await;
        let kiran = r.t.one("Employee", json!({"first_name": "Kiran"})).await;
        r.assign(&kiran, &r.night, 10, 10).await;
        refused(
            r.t.try_ins(&r.hr, "ShiftSwapRequest", json!({"employee": kiran["id"], "with_employee": r.asha_emp["id"], "swap_date": r.on(10)})).await,
            "already has a swap",
        );
    });
}

// ───────────── overtime and time off in lieu (hr-9, HR-04) ─────────────

/// An 8-hour Day shift; Asha (reports to Maya, a Leave Approver) on it; a time-off type and a working-day rule.
struct Ot {
    t: T,
    asha: Ctx,
    maya: Ctx,
    asha_emp: Doc,
    day: Doc,
    rule: Doc,
    toil: Doc,
}

/// The latest weekday before today (the suite's company list makes Saturdays and Sundays weekly offs).
fn last_weekday(t: &T, back: i64) -> chrono::NaiveDate {
    use chrono::Datelike;
    let mut d = days_from(t, -back);
    while matches!(d.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun) {
        d -= chrono::Duration::days(1);
    }
    d
}

impl Ot {
    async fn new(slug: &str) -> Ot {
        let t = T::new(slug).await;
        let u = |n: &str| format!("{n}@{slug}.test");
        let asha = t.user(&u("asha"), &["Employee"]).await;
        let maya = t.user(&u("maya"), &["Employee", "Leave Approver"]).await;
        let day = t.ins(&t.admin, "ShiftType", json!({"shift_name": "Day", "start_time": "09:00", "end_time": "17:00"})).await;
        let maya_emp = t.employee("Maya", json!({"user": u("maya")})).await;
        let asha_emp = t.employee("Asha", json!({"user": u("asha"), "reports_to": maya_emp["id"], "default_shift": day["id"]})).await;
        let toil = t.ins(&t.admin, "LeaveType", json!({"leave_type_name": "Time Off in Lieu"})).await;
        let rule = t
            .ins(
                &t.admin,
                "OvertimeRule",
                json!({"rule_name": "Weekday overtime", "company": t.c(), "day_kind": "Working Day", "leave_type": toil["id"], "hours_per_day": "8"}),
            )
            .await;
        Ot { t, asha, maya, asha_emp, day, rule, toil }
    }

    /// Submitted attendance of `hours` on `on`.
    async fn worked(&self, on: chrono::NaiveDate, hours: &str) {
        self.t
            .ins_submit(&self.t.admin, "Attendance", json!({"employee": self.asha_emp["id"], "attendance_date": on.to_string(), "status": "Present", "shift": self.day["id"], "working_hours": hours}))
            .await;
    }

    async fn ask(&self, on: chrono::NaiveDate, hours: &str) -> ferrum_kernel::Result<Doc> {
        self.t.try_ins(&self.asha, "OvertimeRequest", json!({"employee": self.asha_emp["id"], "work_date": on.to_string(), "hours": hours})).await
    }

    async fn approve(&self, req: &Doc) -> Doc {
        self.t.trans(&self.maya, "OvertimeRequest", uid(req), "Approve").await.unwrap_or_else(|e| panic!("approve: {}", describe(&e)))
    }

    async fn balance(&self) -> Decimal {
        let mut tx = self.t.k.db.tenant_tx(self.t.tenant).await.unwrap();
        sqlx::query_scalar("select coalesce(sum(leaves), 0) from e_leave_ledger_entry where tenant_id = $1 and employee = $2 and leave_type = $3")
            .bind(self.t.tenant)
            .bind(uid(&self.asha_emp))
            .bind(uid(&self.toil))
            .fetch_one(&mut *tx)
            .await
            .unwrap()
    }
}

#[test]
fn overtime_on_a_working_day_becomes_time_off() {
    run(async {
        let o = Ot::new("hrot1").await;
        let on = last_weekday(&o.t, 1);
        o.worked(on, "10").await;
        let req = o.ask(on, "2").await.expect("asked");
        assert_eq!(req["rule"], o.rule["id"]);
        assert_eq!(sends(&o.t, "hr.overtime_to_approve").await, 1, "Maya is asked");
        o.approve(&req).await;
        let done = o.t.get("OvertimeRequest", uid(&req)).await;
        assert_eq!((done["status"].clone(), dec(&done["days_credited"])), (json!("Approved"), n("0.25")));
        assert_eq!(o.balance().await, n("0.25"));
        assert_eq!(o.t.get("LeaveAllocation", vid(&json!({"id": done["leave_allocation"]}))).await["docstatus"], json!(1));
        assert_eq!(sends(&o.t, "hr.overtime_decided").await, 1);
    });
}

#[test]
fn overtime_beyond_what_was_recorded_is_refused() {
    run(async {
        let o = Ot::new("hrot2").await;
        let on = last_weekday(&o.t, 1);
        refused(o.ask(on, "1").await, "no attendance");
        o.worked(on, "10").await;
        refused(o.ask(on, "3").await, "2 hours of overtime are recorded");
        let ahead = days_from(&o.t, 2);
        refused(o.ask(ahead, "1").await, "after it is worked");
    });
}

#[test]
fn overtime_on_a_holiday_counts_the_check_in_span() {
    run(async {
        use chrono::Datelike;
        let o = Ot::new("hrot3").await;
        o.t.ins(
            &o.t.admin,
            "OvertimeRule",
            json!({"rule_name": "Day off", "company": o.t.c(), "day_kind": "Holiday or Weekly Off", "leave_type": o.toil["id"], "multiplier": "2"}),
        )
        .await;
        let mut sat = days_from(&o.t, -1);
        while sat.weekday() != chrono::Weekday::Sat {
            sat -= chrono::Duration::days(1);
        }
        for (time, kind) in [("10:00:00", "IN"), ("14:30:00", "OUT")] {
            o.t.ins(&o.t.admin, "EmployeeCheckin", json!({"employee": o.asha_emp["id"], "log_type": kind, "log_time": format!("{sat}T{time}")})).await;
        }
        refused(o.ask(sat, "5").await, "4.5 hours");
        let req = o.ask(sat, "4").await.expect("asked");
        o.approve(&req).await;
        assert_eq!(o.balance().await, n("1"), "4 hours at twice, 8 hours a day");
    });
}

#[test]
fn a_second_credit_goes_onto_the_open_allocation() {
    run(async {
        let o = Ot::new("hrot4").await;
        let (d1, d2) = (last_weekday(&o.t, 1), last_weekday(&o.t, 3));
        let (d1, d2) = (d1.max(d2), d1.min(d2));
        o.worked(d2, "10").await;
        o.worked(d1, "12").await;
        let first = o.ask(d2, "2").await.expect("first");
        o.approve(&first).await;
        let second = o.ask(d1, "4").await.expect("second");
        o.approve(&second).await;
        let (a, b) = (o.t.get("OvertimeRequest", uid(&first)).await, o.t.get("OvertimeRequest", uid(&second)).await);
        assert_eq!(a["leave_allocation"], b["leave_allocation"], "one allocation");
        assert_eq!(o.balance().await, n("0.75"));
    });
}

#[test]
fn the_monthly_cap_is_kept() {
    run(async {
        let o = Ot::new("hrot5").await;
        o.t.k.update(&o.t.admin, "OvertimeRule", uid(&o.rule), obj(json!({"max_hours_per_month": "3"})), None).await.expect("cap");
        use chrono::Datelike;
        // Two weekdays of one month before today.
        // Only days of yesterday's month (on 2 Dec the search walked back to December of the year before).
        let mut days = Vec::new();
        let first = days_from(&o.t, -1);
        let mut d = first;
        while days.len() < 2 && d.month() == first.month() {
            if !matches!(d.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun) {
                days.push(d);
            }
            d -= chrono::Duration::days(1);
        }
        if days.len() < 2 {
            return; // ponytail: the first days of a month have no two earlier weekdays in it; the check needs them.
        }
        for on in &days {
            o.worked(*on, "11").await;
        }
        o.ask(days[0], "2").await.expect("2 of 3");
        refused(o.ask(days[1], "2").await, "at most 3 hours a month");
        o.ask(days[1], "1").await.expect("the third hour");
    });
}

#[test]
fn an_employee_asks_only_for_themselves_and_does_not_approve_it() {
    run(async {
        let o = Ot::new("hrot6").await;
        let on = last_weekday(&o.t, 1);
        let maya_emp = o.t.one("Employee", json!({"first_name": "Maya"})).await;
        o.t.ins_submit(
            &o.t.admin,
            "Attendance",
            json!({"employee": maya_emp["id"], "attendance_date": on.to_string(), "status": "Present", "shift": o.day["id"], "working_hours": "10"}),
        )
        .await;
        assert!(o.t.try_ins(&o.asha, "OvertimeRequest", json!({"employee": maya_emp["id"], "work_date": on.to_string(), "hours": "1"})).await.is_err());
        o.worked(on, "10").await;
        let req = o.ask(on, "1").await.expect("asked");
        assert!(o.t.trans(&o.asha, "OvertimeRequest", uid(&req), "Approve").await.is_err(), "not her own");
    });
}

#[test]
fn cancelling_an_approved_request_takes_the_days_back() {
    run(async {
        let o = Ot::new("hrot7").await;
        let on = last_weekday(&o.t, 1);
        o.worked(on, "16").await;
        let req = o.ask(on, "8").await.expect("asked");
        o.approve(&req).await;
        assert_eq!(o.balance().await, n("1"));
        o.t.trans(&o.maya, "OvertimeRequest", uid(&req), "Cancel").await.expect("cancelled");
        assert_eq!(o.balance().await, Decimal::ZERO);
        assert_eq!(o.t.get("OvertimeRequest", uid(&req)).await["status"], json!("Cancelled"));
    });
}

#[test]
fn one_request_per_person_and_day() {
    run(async {
        let o = Ot::new("hrot8").await;
        let on = last_weekday(&o.t, 1);
        o.worked(on, "12").await;
        o.ask(on, "1").await.expect("first");
        assert!(o.ask(on, "1").await.is_err(), "a second for the day");
    });
}

// ───────────── clocks: the person's own check-in, Edge punches, a clock that calls in (S14-13) ─────────────

async fn checkins_of(t: &T, emp: &Doc) -> Vec<Doc> {
    t.list(&t.admin, "EmployeeCheckin", json!({"employee": emp["id"]})).await
}

/// An Edge fact `attendance.punch` as the operations ledger enqueues it, handled by the event sinks.
async fn edge_punch(t: &T, user: &str, at: &str) {
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    let fact = Uuid::now_v7();
    let payload = json!({"fact": fact, "site": null, "kind": "edge.event", "at": at, "actor": null,
        "body": {"device": Uuid::now_v7(), "name": "attendance.punch", "value": {"user": user, "at": at, "kind": "IN"}}});
    ferrum_kernel::outbox::enqueue(&mut tx, t.tenant, "ops.fact.edge.event", None, Some(fact), payload).await.unwrap();
    tx.commit().await.unwrap();
    // Other scenarios' events share the outbox: dispatch until this tenant's own are processed, not on a count.
    for _ in 0..600 {
        t.k.dispatch_outbox_once().await.unwrap();
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        let waiting: i64 = sqlx::query_scalar("select count(*) from outbox where tenant_id = $1 and topic = 'ops.fact.edge.event' and processed_at is null")
            .bind(t.tenant)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        if waiting == 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the punch was never handled");
}

#[test]
fn self_checkin_finds_employee() {
    run(async {
        let t = T::new("hrck1").await;
        let me = t.user("asha@hrck1.test", &["Employee"]).await;
        let asha = t.employee("Asha", json!({"user": "asha@hrck1.test"})).await;
        let made = t.ins(&me, "EmployeeCheckin", json!({"log_type": "IN"})).await;
        assert_eq!(made["employee"], asha["id"], "the signed-in person's employee");
        let stranger = t.user("guest@hrck1.test", &["Employee"]).await;
        refused(t.try_ins(&stranger, "EmployeeCheckin", json!({"log_type": "IN"})).await, "you are not an employee of this workspace");
    });
}

/// An app's `call_tx` context: the system with the app named and the person's address kept.
fn by_app(me: &Ctx) -> Ctx {
    let mut app = ferrum_domain::util::elevated(me);
    app.app = Some("pos".into());
    app
}

#[test]
fn an_apps_check_in_finds_the_person_s_employee() {
    run(async {
        let t = T::new("hrca1").await;
        let me = t.user("asha@hrca1.test", &["Employee"]).await;
        let asha = t.employee("Asha", json!({"user": "asha@hrca1.test"})).await;
        let made = t.ins(&by_app(&me), "EmployeeCheckin", json!({"log_type": "IN", "device_id": "Front till"})).await;
        assert_eq!(made["employee"], asha["id"], "the person at the app's screen is the employee");
        assert_eq!(made["device_id"], "Front till");
    });
}

#[test]
fn an_app_cannot_name_another_employee() {
    run(async {
        let t = T::new("hrca2").await;
        let me = t.user("asha@hrca2.test", &["Employee"]).await;
        t.employee("Asha", json!({"user": "asha@hrca2.test"})).await;
        let ravi = t.employee("Ravi", json!({"attendance_device_id": "D-7"})).await;
        let app = by_app(&me);
        let words = "an app checks in the person at its screen: leave the employee empty";
        refused(t.try_ins(&app, "EmployeeCheckin", json!({"log_type": "IN", "employee": ravi["id"]})).await, words);
        refused(t.try_ins(&app, "EmployeeCheckin", json!({"log_type": "IN", "employee_device_id": "D-7"})).await, words);
        assert!(checkins_of(&t, &ravi).await.is_empty(), "Ravi gets no check-in from Asha's screen");
    });
}

#[test]
fn an_apps_check_in_for_a_stranger_is_refused() {
    run(async {
        let t = T::new("hrca3").await;
        let guest = t.user("guest@hrca3.test", &[]).await;
        refused(t.try_ins(&by_app(&guest), "EmployeeCheckin", json!({"log_type": "IN"})).await, "you are not an employee of this workspace");
    });
}

#[test]
fn an_apps_check_in_keeps_the_seven_day_rule() {
    run(async {
        let t = T::new("hrca4").await;
        let me = t.user("asha@hrca4.test", &["Employee"]).await;
        t.employee("Asha", json!({"user": "asha@hrca4.test"})).await;
        refused(
            own_checkin(&t, &by_app(&me), chrono::Utc::now() - chrono::Duration::days(8)).await,
            "Too old to record from a device: ask HR or file an attendance request",
        );
    });
}

#[test]
fn edge_punch_once() {
    run(async {
        let t = T::new("hrck2").await;
        let asha = t.employee("Asha", json!({"attendance_device_id": "D-7"})).await;
        edge_punch(&t, "D-7", "2026-11-10T03:30:00Z").await;
        edge_punch(&t, "D-7", "2026-11-10T03:30:00Z").await;
        let got = checkins_of(&t, &asha).await;
        assert_eq!(got.len(), 1, "one check-in for one punch sent twice: {got:?}");
    });
}

#[test]
fn edge_punch_unknown_user_recorded_failed() {
    run(async {
        let t = T::new("hrck3").await;
        let asha = t.employee("Asha", json!({"attendance_device_id": "D-7"})).await;
        edge_punch(&t, "NOBODY", "2026-11-10T03:30:00Z").await;
        assert!(checkins_of(&t, &asha).await.is_empty());
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        let waiting: i64 = sqlx::query_scalar("select count(*) from outbox where tenant_id = $1 and topic = 'ops.fact.edge.event' and processed_at is null")
            .bind(t.tenant)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(waiting, 0, "dropped with a log line, not retried");
    });
}

#[test]
fn inbound_clock_maps_punch() {
    run(async {
        let t = T::new("hrck4").await;
        let asha = t.employee("Asha", json!({"attendance_device_id": "D-9"})).await;
        let described = ferrum_app_hr::packages()
            .unwrap()
            .into_iter()
            .filter_map(|p| serde_json::to_value(&p.manifest).ok())
            .flat_map(|m| m["connections"].as_array().cloned().unwrap_or_default())
            .find(|c| c["name"] == "hr_attendance_device")
            .expect("the package offers the clock");
        let input: ferrum_kernel::connections::ConnectionInput = serde_json::from_value(json!({"name": "hr_attendance_device", "label": "Clock",
            "description": described["description"], "secrets": {"token": "clock-Token-77"}, "enabled": true}))
        .unwrap();
        let id = t.k.save_connection_def(&t.admin, None, &input).await.expect("taken up");
        let headers = std::collections::BTreeMap::from([("authorization".to_string(), "clock-Token-77".to_string())]);
        let body = r#"{"punches": [{"user": "D-9", "time": "2026-11-10T09:00:00+05:30", "kind": "IN", "device": "front door"}]}"#;
        t.k.connection_inbound(id, &headers, &std::collections::BTreeMap::new(), body.as_bytes()).await.expect("accepted");
        // Only this workspace's queued jobs are made due, and only those not held by another run (never every workspace's).
        let drain = || async {
            for _ in 0..5 {
                let mut tx = t.k.db.system_tx().await.unwrap();
                sqlx::query("update job set run_at = now() where tenant_id = $1 and id in (select id from job where tenant_id = $1 and status = 'queued' for update skip locked)")
                    .bind(t.tenant)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
                while t.k.run_jobs_once(4).await.unwrap() > 0 {}
            }
        };
        drain().await;
        let got = checkins_of(&t, &asha).await;
        assert_eq!(got.len(), 1, "{got:?}");
        let one = t.get("EmployeeCheckin", uid(&got[0])).await;
        assert_eq!((one["log_type"].clone(), one["device_id"].clone()), (json!("IN"), json!("front door")));
        assert!(
            t.k.connection_inbound(id, &std::collections::BTreeMap::new(), &std::collections::BTreeMap::new(), body.as_bytes()).await.is_err(),
            "no token, refused"
        );
    });
}

// ───────────── checking in without a connection (S13-A2, server half) ─────────────

async fn own_checkin(t: &T, me: &Ctx, at: chrono::DateTime<chrono::Utc>) -> ferrum_kernel::Result<Doc> {
    t.try_ins(me, "EmployeeCheckin", json!({"log_type": "IN", "log_time": at.to_rfc3339()})).await
}

#[test]
fn an_own_check_in_ahead_of_the_clock_is_refused() {
    run(async {
        let t = T::new("hrof1").await;
        let me = t.user("asha@hrof1.test", &["Employee"]).await;
        t.employee("Asha", json!({"user": "asha@hrof1.test"})).await;
        refused(own_checkin(&t, &me, chrono::Utc::now() + chrono::Duration::minutes(20)).await, "ahead of the server's clock");
    });
}

#[test]
fn an_own_check_in_older_than_7_days_is_refused() {
    run(async {
        let t = T::new("hrof2").await;
        let me = t.user("asha@hrof2.test", &["Employee"]).await;
        t.employee("Asha", json!({"user": "asha@hrof2.test"})).await;
        refused(own_checkin(&t, &me, chrono::Utc::now() - chrono::Duration::days(8)).await, "Too old to record from a device");
    });
}

#[test]
fn hr_may_record_any_time() {
    run(async {
        let t = T::new("hrof3").await;
        let hr = t.user("hr@hrof3.test", &["HR Manager"]).await;
        let asha = t.employee("Asha", json!({})).await;
        let old = (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339();
        let made = t.ins(&hr, "EmployeeCheckin", json!({"employee": asha["id"], "log_type": "IN", "log_time": old})).await;
        assert!(made["sent_late_minutes"].is_null());
    });
}

#[test]
fn a_late_check_in_records_its_minutes() {
    run(async {
        let t = T::new("hrof4").await;
        let me = t.user("asha@hrof4.test", &["Employee"]).await;
        t.employee("Asha", json!({"user": "asha@hrof4.test"})).await;
        let late = own_checkin(&t, &me, chrono::Utc::now() - chrono::Duration::minutes(45)).await.expect("recorded");
        let minutes = late["sent_late_minutes"].as_i64().expect("minutes");
        assert!((44..=46).contains(&minutes), "{minutes}");
        let now = own_checkin(&t, &me, chrono::Utc::now()).await.expect("recorded");
        assert!(now["sent_late_minutes"].is_null(), "on time");
    });
}

#[test]
fn the_place_is_judged_by_the_position_taken() {
    run(async {
        let t = T::new("hrof5").await;
        let me = t.user("asha@hrof5.test", &["Employee"]).await;
        let office = t
            .ins(
                &t.admin,
                "Branch",
                json!({"branch_name": "Office", "latitude": "12.9716", "longitude": "77.5946", "radius": 200, "check_in_place_rule": "Warn"}),
            )
            .await;
        t.employee("Asha", json!({"user": "asha@hrof5.test", "branch": office["id"]})).await;
        let at = (chrono::Utc::now() - chrono::Duration::minutes(30)).to_rfc3339();
        let inside =
            t.ins(&me, "EmployeeCheckin", json!({"log_type": "IN", "log_time": at, "latitude": "12.9717", "longitude": "77.5947", "accuracy": "10"})).await;
        assert_eq!(
            (inside["place_check"].clone(), inside["sent_late_minutes"].as_i64().is_some()),
            (json!("Inside"), true),
            "sent late, judged where it was made"
        );
    });
}

#[test]
fn a_repeat_is_one_check_in() {
    run(async {
        let t = T::new("hrof6").await;
        let me = t.user("asha@hrof6.test", &["Employee"]).await;
        let asha = t.employee("Asha", json!({"user": "asha@hrof6.test"})).await;
        let at = chrono::Utc::now() - chrono::Duration::minutes(10);
        own_checkin(&t, &me, at).await.expect("first");
        assert!(matches!(own_checkin(&t, &me, at).await, Err(Error::Conflict(_))), "the same moment again is the same check-in");
        assert_eq!(t.list(&t.admin, "EmployeeCheckin", json!({"employee": asha["id"]})).await.len(), 1);
    });
}

async fn opening(t: &T, closes_on: chrono::NaiveDate) -> Doc {
    let eng = t.ins(&t.admin, "Designation", json!({"designation_name": format!("Engineer {closes_on}")})).await;
    t.ins(&t.admin, "JobOpening", json!({"job_title": "Backend Engineer", "company": t.c(), "designation": eng["id"], "closes_on": closes_on.to_string()}))
        .await
}

#[test]
fn the_upkeep_closes_an_opening_on_the_record_path() {
    run(async {
        let t = T::new("hrrt7").await;
        let o = opening(&t, t.admin.today() - chrono::Days::new(1)).await;
        let before = o["version"].as_i64().unwrap();
        ferrum_app_hr::upkeep(&t.k, t.tenant).await.unwrap();
        let after = t.get("JobOpening", uid(&o)).await;
        assert_eq!((after["status"].clone(), after["version"].as_i64()), (json!("Closed"), Some(before + 1)));
        ferrum_app_hr::upkeep(&t.k, t.tenant).await.unwrap();
        assert_eq!(t.get("JobOpening", uid(&o)).await["version"].as_i64(), Some(before + 1), "closed once");
    });
}

#[test]
fn an_opening_closes_on_the_workspaces_day() {
    run(async {
        let mut t = T::new("hrrt8").await;
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        let db_day: chrono::NaiveDate = sqlx::query_scalar("select current_date").fetch_one(&mut *tx).await.unwrap();
        drop(tx);
        // A zone whose day is not the database's: behind it, or ahead of it.
        let mut differs = None;
        for zone in ["Pacific/Pago_Pago", "Pacific/Kiritimati"] {
            t.k.update_tenant_settings(&t.admin, &obj(json!({"timezone": zone}))).await.expect("the workspace's zone");
            t.admin = t.k.load_ctx(t.tenant, t.admin.user, None, "it".into()).await.expect("admin");
            if t.admin.today() != db_day {
                differs = Some(t.admin.today());
                break;
            }
        }
        let today = differs.expect("one of the two zones' day is not the database's");
        if today < db_day {
            let o = opening(&t, today).await;
            ferrum_app_hr::upkeep(&t.k, t.tenant).await.unwrap();
            assert_eq!(t.get("JobOpening", uid(&o)).await["status"], json!("Open"), "it closes after its day, the workspace's");
        } else {
            let o = opening(&t, today - chrono::Days::new(1)).await;
            ferrum_app_hr::upkeep(&t.k, t.tenant).await.unwrap();
            assert_eq!(t.get("JobOpening", uid(&o)).await["status"], json!("Closed"), "its day has passed in the workspace");
        }
    });
}

#[test]
fn an_employee_is_found_by_sign_in_and_nothing_more() {
    run(async {
        let t = T::new("hrrt9").await;
        let hr = t.user("hr@hrrt9.test", &["HR Manager"]).await;
        let me = t.user("asha@hrrt9.test", &["Employee"]).await;
        let asha = t.employee("Asha", json!({"user": "asha@hrrt9.test", "bank_account_no": "123456789012"})).await;
        let find = |email: &str| ferrum_kernel::capability::Invocation::new("hr.company.find_employee", json!({"id": t.c(), "params": {"email": email}}));
        let found = t.k.invoke(&hr, find("Asha@HRRT9.test")).await.expect("found");
        assert_eq!(found.result, json!({"employee": asha["id"]}), "the id and nothing else");
        assert_eq!(t.k.invoke(&hr, find("nobody@hrrt9.test")).await.expect("asked").result, json!({"employee": null}));
        assert_eq!(t.k.invoke(&me, find("asha@hrrt9.test")).await.map_err(|e| e.code()).unwrap_err(), "forbidden");
        let c = t.k.catalog(&t.admin).into_iter().find(|c| c.id == "hr.company.find_employee").expect("offered");
        assert_eq!(serde_json::to_value(c.effect).unwrap(), json!("query"));
    });
}

#[test]
fn the_people_directory_operation_shows_members_the_directory_and_addresses_only_to_hr() {
    run(async {
        let t = T::new("hrpeople").await;
        let hr = t.user("hr@hrpeople.test", &["HR User"]).await;
        let me = t.user("asha@hrpeople.test", &["Employee"]).await;
        let nobody = t.user("nobody@hrpeople.test", &[]).await;
        let eng = t.ins(&t.admin.clone(), "Department", json!({"department_name": "Engineering", "company": t.c()})).await;
        let ops = t.ins(&t.admin.clone(), "Department", json!({"department_name": "Operations", "company": t.c()})).await;
        let dev = t.ins(&t.admin.clone(), "Designation", json!({"designation_name": "Developer"})).await;
        let pune = t.ins(&t.admin.clone(), "Branch", json!({"branch_name": "Pune"})).await;
        let boss = t.employee("Bina", json!({"department": ops["id"], "company_email": "bina@work.test", "cell_number": "+919800000001"})).await;
        let asha = t
            .employee(
                "Asha",
                json!({"user": "asha@hrpeople.test", "department": eng["id"], "designation": dev["id"], "branch": pune["id"], "reports_to": boss["id"],
                       "company_email": "asha@work.test", "cell_number": "+919800000002", "bank_account_no": "123456789012"}),
            )
            .await;
        let gone = t.employee("Gita", json!({"department": eng["id"]})).await;
        t.k.update(&t.admin, "Employee", uid(&gone), obj(json!({"status": "Inactive"})), None).await.expect("inactive");
        let ask = |params: Value| ferrum_kernel::capability::Invocation::new("hr.company.people", json!({"id": t.c(), "params": params}));

        // A workspace role naming the action is enough: no read on Company or on any employee (Intranet's members). It
        // gets the directory's fields, sorted by name, and no sign-in address.
        own_role(&t, "Reader Of News", json!([{"entity": "Company", "actions": ["people"]}])).await;
        let reader = t.user("reader@hrpeople.test", &["Reader Of News"]).await;
        let seen = t.k.invoke(&reader, ask(json!({}))).await.expect("a role naming the action reads the directory").result;
        assert_eq!(seen["truncated"], json!(false));
        let names: Vec<&str> = seen["people"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["Asha Test", "Bina Test"], "active only, by name: {seen}");
        assert_eq!(
            seen["people"][0],
            json!({"employee": asha["id"], "name": "Asha Test", "designation": "Developer", "department": "Engineering", "branch": "Pune",
                   "manager": "Bina Test", "email": "asha@work.test"}),
            "the directory's fields, never phone, dates, pay, ids of other records or the sign-in"
        );

        // Someone who reads every employee's sign-in gets it too.
        let full = t.k.invoke(&hr, ask(json!({"department": "ENGINEERING"}))).await.expect("HR reads it").result;
        assert_eq!(full["people"].as_array().unwrap().len(), 1, "a filter narrows, letter case aside: {full}");
        assert_eq!(full["people"][0]["user"], json!("asha@hrpeople.test"));
        for (params, n) in
            [(json!({"q": "bin"}), 1), (json!({"designation": "developer", "branch": "pune"}), 1), (json!({"branch": "Mumbai"}), 0), (json!({"limit": 1}), 1)]
        {
            let got = t.k.invoke(&hr, ask(params.clone())).await.expect("filtered").result;
            assert_eq!(got["people"].as_array().unwrap().len(), n, "{params}: {got}");
        }
        assert_eq!(t.k.invoke(&hr, ask(json!({"limit": 1}))).await.unwrap().result["truncated"], json!(true));
        for bad in [json!({"limit": 5001}), json!({"limit": 0}), json!({"q": "x".repeat(101)})] {
            assert_eq!(t.k.invoke(&hr, ask(bad.clone())).await.map_err(|e| e.code()).unwrap_err(), "validation_failed", "{bad}");
        }

        // A member of the workspace with no grant, the Employee role alone (until a package role may name the action), and a
        // portal person, are refused.
        assert_eq!(t.k.invoke(&nobody, ask(json!({}))).await.map_err(|e| e.code()).unwrap_err(), "forbidden");
        assert_eq!(t.k.invoke(&me, ask(json!({}))).await.map_err(|e| e.code()).unwrap_err(), "forbidden");
        let id = t.k.create_user(&t.admin, "cy@cust.test", "Cy", None, &[], false).await.expect("user");
        t.k.set_user_kind(&t.admin, id, "portal").await.expect("portal");
        let cy = t.k.load_ctx(t.tenant, id, None, "it".into()).await.expect("ctx");
        assert_eq!(t.k.invoke(&cy, ask(json!({}))).await.map_err(|e| e.code()).unwrap_err(), "forbidden");

        let c = t.k.catalog(&t.admin).into_iter().find(|c| c.id == "hr.company.people").expect("offered");
        assert_eq!(serde_json::to_value(c.effect).unwrap(), json!("query"));
    });
}

/// hr-amount-precision: an amount a person types on a claim, an advance or a payment is refused where it is typed when
/// it is finer than the company's currency (INR, two decimals), not by the journal later on a field they never named.
#[test]
fn amounts_finer_than_the_currency_are_refused_where_they_are_typed() {
    run(async {
        let t = T::new("hrprec").await;
        let hr = t.user("hr@hrprec.test", &["HR Manager"]).await;
        let me = t.user("me@hrprec.test", &["Employee"]).await;
        let e = t.employee("Eli", json!({"user": "me@hrprec.test"})).await;
        let food = t.one("ExpenseClaimType", json!({"expense_type": "Food"})).await;
        let line = |amount: &str| json!({"expense_date": "2026-10-20", "expense_type": food["id"], "amount": amount});
        let claim = |extra: Value| {
            let mut v = obj(json!({"employee": e["id"], "posting_date": "2026-10-20", "expenses": [line("300")]}));
            v.extend(obj(extra));
            Value::Object(v)
        };
        for (extra, field) in [
            (json!({"expenses": [line("100.005")]}), "amount"),
            (
                json!({"expenses": [{"expense_date": "2026-10-20", "expense_type": food["id"], "amount": "300", "sanctioned_amount": "250.505"}]}),
                "sanctioned_amount",
            ),
            (json!({"taxes": [{"account_head": t.account("Input Tax").await, "description": "GST", "tax_amount": "1.234"}]}), "tax_amount"),
        ] {
            let got = t.try_ins(&me, "ExpenseClaim", claim(extra.clone())).await;
            refused(got, field);
            let again = t.try_ins(&me, "ExpenseClaim", claim(extra)).await.map_err(|e| describe(&e)).unwrap_err();
            assert!(again.contains("more decimals than INR has (2)"), "{field}: {again}");
        }
        let ok = t.ins(&me, "ExpenseClaim", claim(json!({"expenses": [line("100.50")]}))).await;
        assert_eq!(dec(&ok["total_claimed_amount"]), n("100.50"), "at the precision, taken as typed");

        refused(
            t.try_ins(&me, "EmployeeAdvance", json!({"employee": e["id"], "purpose": "Visit", "advance_amount": "5000.001"})).await,
            "more decimals than INR has (2)",
        );
        let adv = t.ins(&me, "EmployeeAdvance", json!({"employee": e["id"], "purpose": "Visit", "advance_amount": "5000"})).await;
        let adv = t.submit(&hr, "EmployeeAdvance", uid(&adv)).await;
        refused(t.k.run_action(&hr, "EmployeeAdvance", uid(&adv), "make_payment_entry", json!({"amount": "10.005"})).await, "more decimals than INR has (2)");
        let pay = t.act(&hr, "EmployeeAdvance", uid(&adv), "make_payment_entry", json!({"amount": "10.50"})).await;
        assert_eq!(pay["docstatus"], json!(0), "an amount at the precision makes the draft");
    });
}

/// declare-lists: a list parameter as declared reaches the handler; an item of another kind, a list too long or a
/// single value where a list is declared is refused before it.
#[test]
fn list_parameters_reach_their_handlers_as_declared() {
    run(async {
        let t = T::new("hrlists").await;
        let hr = t.user("hr@hrlists.test", &["HR Manager", "HR User"]).await;
        let a = t.employee("Ana", json!({})).await;
        t.employee("Bo", json!({})).await;
        let list = t.ins(&t.admin.clone(), "HolidayList", json!({"holiday_list_name": "Lists", "from_date": "2026-01-01", "to_date": "2026-01-31"})).await;
        let after = t.act(&t.admin.clone(), "HolidayList", uid(&list), "add_weekly_offs", json!({"weekdays": ["Sunday"]})).await;
        assert_eq!(after["total_holidays"], json!(4), "the four Sundays of January 2026");
        for bad in [json!({"weekdays": ["Funday"]}), json!({"weekdays": "Sunday"}), json!({"weekdays": vec!["Sunday"; 8]})] {
            let got = t.k.run_action(&t.admin, "HolidayList", uid(&list), "add_weekly_offs", bad.clone()).await;
            refused(got, "weekdays");
        }
        let leave = t.one("LeaveType", json!({"leave_type_name": "Casual Leave"})).await;
        let policy =
            t.ins(&hr, "LeavePolicy", json!({"title": "Lists", "leave_policy_details": [{"leave_type": leave["id"], "annual_allocation": "12"}]})).await;
        let only = json!({"from_date": "2026-01-01", "to_date": "2026-12-31", "employees": [a["id"]]});
        let done = t.act(&hr, "LeavePolicy", uid(&policy), "assign_allocations", only).await;
        assert_eq!(done["created"], json!(1), "only the employee listed: {done}");
        let wrong = json!({"from_date": "2026-01-01", "to_date": "2026-12-31", "employees": ["not an id"]});
        refused(t.k.run_action(&hr, "LeavePolicy", uid(&policy), "assign_allocations", wrong).await, "employees");
    });
}

#[test]
fn recruitment_lifecycle_and_appraisal() {
    run(talent_scenario());
}

#[test]
fn hire_to_retire() {
    run(retire_scenario());
}

#[test]
fn employer_contributions() {
    run(contribution_scenario());
}

#[test]
fn payslip_print() {
    run(payslip_print_scenario());
}

#[test]
fn opening_figures_and_a_leavers_tax() {
    run(opening_scenario());
}

#[test]
fn notice_and_full_and_final_settlement() {
    run(notice_scenario());
}

#[test]
fn payroll_corrections_off_cycle_and_held_salaries() {
    run(corrections_scenario());
}

#[test]
fn carried_salary_paid_once_by_two_bank_entries_at_once() {
    run(carried_scenario(false));
}

#[test]
fn carried_salary_paid_once_when_recorded_paid_elsewhere_meanwhile() {
    run(carried_scenario(true));
}

#[test]
fn salary_arrears() {
    run(arrears_scenario());
}

#[test]
fn benefits() {
    run(benefits_scenario());
}

#[test]
fn overtime_paid_through_payroll() {
    run(overtime_pay_scenario());
}

#[test]
fn pay_that_repeats() {
    run(repeats_scenario());
}

#[test]
fn employee_loans() {
    run(loans_scenario());
}

#[test]
fn changes_after_payroll() {
    run(late_changes_scenario());
}

#[test]
fn payroll_dates_on_the_workspaces_day() {
    run(workspace_day_scenario());
}

#[test]
fn employee_documents_with_expiry() {
    run(documents_scenario());
}

#[test]
fn onboarding_and_offboarding_from_templates() {
    run(checklist_scenario());
}

#[test]
fn statutory_formulas_as_configuration() {
    run(statutory_scenario());
}

#[test]
fn check_ins_with_place_and_proof() {
    run(place_scenario());
}

#[test]
fn recruiting_approvals_ship_with_the_package() {
    run(shipped_approvals());
}

#[test]
fn recruiting_pipeline() {
    run(pipeline_scenario());
}

#[test]
fn hr_and_payroll_without_erp() {
    run(alone_scenario());
}

/// HR and payroll in a workspace without ERP (Ferrum docs/plan/apps-ui.md §13): no expense claims,
/// accounts or journals; a payroll run makes and submits salary slips and posts nothing.
async fn alone_scenario() {
    let t = T::with("hralone", &["payroll"]).await;
    let schema = t.admin.schema.clone();
    assert_eq!(schema.packages, ["core", "hr", "payroll"]);
    for erp in ["Account", "JournalEntry", "ExpenseClaim", "EmployeeAdvance", "FullAndFinalStatement", "SalaryComponentAccount"] {
        assert!(schema.entity(erp).is_none(), "{erp} without ERP");
    }
    let separation = schema.entity("EmployeeSeparation").unwrap();
    assert!(separation.def.actions.iter().all(|a| a.name != "make_full_and_final"), "settled through ERP, so only with it");
    let pe = schema.entity("PayrollEntry").unwrap();
    assert!(pe.field("payroll_payable_account").is_none() && pe.def.actions.iter().all(|a| a.name != "make_bank_entry"));
    assert!(schema.entity("Employee").unwrap().field("payroll_cost_center").is_none());

    let asha = t.employee("Asha", json!({})).await;
    let flat = t
        .ins(
            &t.admin,
            "SalaryComponent",
            json!({"component_name": "Flat Pay", "abbr": "FLAT", "component_type": "Earning", "amount": "30000", "depends_on_payment_days": false}),
        )
        .await;
    let st = t
        .ins_submit(
            &t.admin,
            "SalaryStructure",
            json!({"structure_name": "Flat", "company": t.c(), "payroll_frequency": "Monthly", "earnings": [{"salary_component": flat["id"]}]}),
        )
        .await;
    t.ins_submit(
        &t.admin,
        "SalaryStructureAssignment",
        json!({"employee": asha["id"], "salary_structure": st["id"], "from_date": "2026-04-01", "base": "30000"}),
    )
    .await;
    let pe =
        t.ins(&t.admin, "PayrollEntry", json!({"company": t.c(), "posting_date": "2026-09-30", "start_date": "2026-09-01", "end_date": "2026-09-30"})).await;
    let pe = t.act(&t.admin, "PayrollEntry", uid(&pe), "get_employees", json!({})).await;
    let pe_id = vid(&pe);
    t.submit(&t.admin, "PayrollEntry", pe_id).await;
    t.act(&t.admin, "PayrollEntry", pe_id, "create_salary_slips", json!({})).await;
    let done = t.act(&t.admin, "PayrollEntry", pe_id, "submit_salary_slips", json!({})).await;
    assert_eq!(done["status"], json!("Slips Submitted"));
    let slips = t.list(&t.admin, "SalarySlip", json!({"payroll_entry": pe_id.to_string()})).await;
    assert_eq!((slips.len(), dec(&slips[0]["net_pay"])), (1, n("30000")));
}

// ───────────────────────────── helpers ─────────────────────────────

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap_or_else(|| panic!("not an object: {v}"))
}

fn dec(v: &Value) -> Decimal {
    match v {
        Value::String(s) => Decimal::from_str(s).unwrap_or_else(|_| panic!("not a decimal: {s}")),
        Value::Number(n) => Decimal::from_str(&n.to_string()).unwrap(),
        Value::Null => Decimal::ZERO,
        other => panic!("not a decimal: {other}"),
    }
}

fn n(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn uid(doc: &Doc) -> Uuid {
    doc["id"].as_str().unwrap().parse().unwrap()
}

fn vid(v: &Value) -> Uuid {
    v["id"].as_str().unwrap().parse().unwrap()
}

fn describe(e: &Error) -> String {
    match e {
        Error::Validation(f) => f.iter().map(|x| format!("{}: {}", x.field, x.message)).collect::<Vec<_>>().join("; "),
        other => other.to_string(),
    }
}

#[track_caller]
fn refused<T: std::fmt::Debug>(r: ferrum_kernel::Result<T>, needle: &str) {
    match r {
        Ok(v) => panic!("expected a refusal containing '{needle}', got {v:?}"),
        Err(e) => assert!(describe(&e).contains(needle), "expected '{needle}' in: {}", describe(&e)),
    }
}

#[track_caller]
fn forbidden<T: std::fmt::Debug>(r: ferrum_kernel::Result<T>) {
    assert!(matches!(r, Err(Error::Forbidden(_))), "expected forbidden, got {r:?}");
}

struct T {
    k: Arc<Kernel>,
    tenant: Uuid,
    admin: Ctx,
    company: Uuid,
}

impl T {
    /// A workspace with HR and payroll and their connectors with ERP.
    async fn new(slug: &str) -> T {
        T::with(slug, &["hr_erp", "payroll_erp"]).await
    }

    async fn with(slug: &str, packages: &[&str]) -> T {
        T::on(kernel().await, slug, packages).await
    }

    async fn on(k: Arc<Kernel>, slug: &str, packages: &[&str]) -> T {
        let tenant = k
            .create_tenant(NewTenant {
                slug: slug.into(),
                name: format!("{slug} Ltd"),
                admin_email: format!("admin@{slug}.test"),
                admin_password: PW.into(),
                admin_name: None,
                packages: packages.iter().map(|s| s.to_string()).collect(),
                settings: Some(json!({"fiscal_year_start_month": 4, "timezone": "Asia/Kolkata"})),
            })
            .await
            .expect("tenant");
        let session = k.login(slug, &format!("admin@{slug}.test"), PW).await.expect("login");
        let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
        // The package's default approvals are switched off here: these suites submit requisitions and offers straight away.
        let admin = if slug == "hrdefaults" {
            admin
        } else {
            let off: Vec<ferrum_kernel::customize::NewCustomization> = ["JobRequisition", "JobOffer"]
                .iter()
                .map(|e| serde_json::from_value(json!({"entity": e, "op": {"op": "set_approval", "on": "submit", "approval": null}})).unwrap())
                .collect();
            k.batch_customizations(&admin, off, false).await.map_err(|e| e.1).expect("approvals off");
            k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx")
        };
        let mut t = T { k, tenant, admin, company: Uuid::nil() };
        let inr = t.one("Currency", json!({"code": "INR"})).await;
        let co = t
            .ins(&t.admin.clone(), "Company", json!({"company_name": format!("{slug} Pvt Ltd"), "abbr": slug.to_uppercase(), "default_currency": inr["id"]}))
            .await;
        t.company = uid(&co);
        // Weekly offs and a national holiday, as the company default.
        let list = t
            .ins(
                &t.admin.clone(),
                "HolidayList",
                json!({"holiday_list_name": "India 2026", "from_date": "2026-01-01", "to_date": "2026-12-31",
                "holidays": [{"holiday_date": "2026-10-02", "description": "Gandhi Jayanti"}]}),
            )
            .await;
        let after = t.act(&t.admin.clone(), "HolidayList", uid(&list), "add_weekly_offs", json!({"weekdays": ["Saturday", "Sunday"]})).await;
        assert_eq!(after["total_holidays"], json!(105), "52 Saturdays + 52 Sundays + 1 holiday");
        t.k.update(&t.admin, "Company", t.company, obj(json!({"hr_default_holiday_list": list["id"]})), None).await.expect("default holiday list");
        t
    }

    fn c(&self) -> String {
        self.company.to_string()
    }

    async fn user(&self, email: &str, roles: &[&str]) -> Ctx {
        let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
        let id = self.k.create_user(&self.admin, email, email, Some(PW), &roles, false).await.unwrap_or_else(|e| panic!("user {email}: {e:?}"));
        self.k.load_ctx(self.tenant, id, None, "it".into()).await.expect("user ctx")
    }

    async fn try_ins(&self, ctx: &Ctx, entity: &str, v: Value) -> ferrum_kernel::Result<Doc> {
        self.k.insert(ctx, entity, obj(v)).await
    }

    async fn ins(&self, ctx: &Ctx, entity: &str, v: Value) -> Doc {
        self.try_ins(ctx, entity, v).await.unwrap_or_else(|e| panic!("insert {entity}: {}", describe(&e)))
    }

    async fn submit(&self, ctx: &Ctx, entity: &str, id: Uuid) -> Doc {
        self.k.submit(ctx, entity, id, None).await.unwrap_or_else(|e| panic!("submit {entity}: {}", describe(&e)))
    }

    async fn ins_submit(&self, ctx: &Ctx, entity: &str, v: Value) -> Doc {
        let d = self.ins(ctx, entity, v).await;
        self.submit(ctx, entity, uid(&d)).await
    }

    async fn act(&self, ctx: &Ctx, entity: &str, id: Uuid, action: &str, params: Value) -> Value {
        self.k.run_action(ctx, entity, id, action, params).await.unwrap_or_else(|e| panic!("{entity}.{action}: {}", describe(&e)))
    }

    async fn trans(&self, ctx: &Ctx, entity: &str, id: Uuid, action: &str) -> ferrum_kernel::Result<Doc> {
        self.k.transition(ctx, entity, id, action, None).await
    }

    async fn get(&self, entity: &str, id: Uuid) -> Doc {
        self.k.get(&self.admin, entity, id, false).await.unwrap_or_else(|e| panic!("get {entity}: {}", describe(&e)))
    }

    async fn list(&self, ctx: &Ctx, entity: &str, filters: Value) -> Vec<Doc> {
        let q = ListQuery { filters: ferrum_kernel::query::parse_filters(&filters).unwrap(), limit: Some(500), ..Default::default() };
        self.k.list(ctx, entity, &q).await.unwrap_or_else(|e| panic!("list {entity}: {}", describe(&e))).rows
    }

    async fn one(&self, entity: &str, filters: Value) -> Doc {
        let rows = self.list(&self.admin, entity, filters.clone()).await;
        assert_eq!(rows.len(), 1, "{entity} {filters}");
        rows[0].clone()
    }

    async fn employee(&self, first: &str, extra: Value) -> Doc {
        let mut v = obj(json!({"first_name": first, "last_name": "Test", "company": self.c(), "date_of_joining": "2024-06-01"}));
        v.extend(obj(extra));
        self.ins(&self.admin.clone(), "Employee", Value::Object(v)).await
    }

    async fn account(&self, name: &str) -> String {
        self.one("Account", json!({"account_name": name, "company": self.c()})).await["id"].as_str().unwrap().to_string()
    }

    /// Debit minus credit on an account (by name) across all postings of the tenant.
    async fn gl(&self, account: &str) -> Decimal {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        let v: Decimal = sqlx::query_scalar(
            "select coalesce(sum(l.debit - l.credit), 0) from journal_line l join e_account a on a.tenant_id = l.tenant_id and a.id = l.account_id \
             where l.tenant_id = $1 and a.account_name = $2",
        )
        .bind(self.tenant)
        .bind(account)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        v
    }

    async fn report(&self, ctx: &Ctx, name: &str, params: &[(&str, &str)]) -> ferrum_kernel::Result<Value> {
        let p: HashMap<String, String> = params.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        ferrum_domain::reports::run(&self.k, ctx, name, &p).await
    }

    async fn scalar_i64(&self, sql: &str, id: Uuid) -> i64 {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).bind(self.tenant).bind(id).fetch_one(&mut *tx).await.unwrap()
    }
}

fn row<'a>(report: &'a Value, key: &str, value: &str) -> &'a Value {
    report["rows"].as_array().unwrap().iter().find(|r| r[key] == json!(value)).unwrap_or_else(|| panic!("no row {key}={value} in {}", report["rows"]))
}

// ───────────────────────────── leave ─────────────────────────────

async fn leave_scenario() {
    let t = T::new("hrleave").await;
    let hr = t.user("hr@hrleave.test", &["HR Manager"]).await;
    let boss = t.user("boss@hrleave.test", &["Employee", "Leave Approver"]).await;
    let other = t.user("other@hrleave.test", &["Employee", "Leave Approver"]).await;
    let peer = t.user("peer@hrleave.test", &["Employee"]).await;
    let me = t.user("me@hrleave.test", &["Employee"]).await;
    let m = t.employee("Maya", json!({"user": "boss@hrleave.test"})).await;
    let e = t.employee("Esha", json!({"user": "me@hrleave.test", "reports_to": m["id"]})).await;
    let o = t.employee("Omar", json!({"user": "other@hrleave.test"})).await;
    let newbie = t.employee("Neel", json!({"date_of_joining": "2026-08-17"})).await;
    let pia = t.employee("Pia", json!({"user": "peer@hrleave.test"})).await;
    let (eid, mid) = (uid(&e), uid(&m));

    // Own access: the employee sees exactly their own employee record.
    let mine = t.list(&me, "Employee", json!({})).await;
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0]["employee_name"], json!("Esha Test"));
    refused(t.k.update(&t.admin, "Employee", mid, obj(json!({"reports_to": e["id"]})), None).await, "cycle");
    refused(
        t.try_ins(&t.admin, "Employee", json!({"first_name": "Ghost", "company": t.c(), "date_of_joining": "2026-01-01", "user": "nobody@hrleave.test"})).await,
        "create the user first",
    );

    let lt = |name: &str| {
        let t = &t;
        let name = name.to_string();
        async move { t.one("LeaveType", json!({"leave_type_name": name})).await["id"].as_str().unwrap().to_string() }
    };
    let (casual, sick, privilege, lwp) = (lt("Casual Leave").await, lt("Sick Leave").await, lt("Privilege Leave").await, lt("Leave Without Pay").await);
    let alloc = |emp: Uuid, lt: &str, from: &str, to: &str, days: &str, cf: bool| json!({"employee": emp.to_string(), "leave_type": lt, "from_date": from, "to_date": to, "new_leaves_allocated": days, "carry_forward": cf});
    let cas_alloc = t.ins_submit(&hr, "LeaveAllocation", alloc(eid, &casual, "2026-01-01", "2026-12-31", "10", false)).await;
    t.ins_submit(&hr, "LeaveAllocation", alloc(eid, &sick, "2026-01-01", "2026-12-31", "1", false)).await;
    refused(t.try_ins(&hr, "LeaveAllocation", alloc(eid, &casual, "2026-06-01", "2027-05-31", "5", false)).await, "overlaps allocation");
    refused(t.try_ins(&hr, "LeaveAllocation", alloc(eid, &casual, "2027-01-01", "2027-12-31", "15", false)).await, "at most 12");
    refused(t.try_ins(&hr, "LeaveAllocation", alloc(eid, &lwp, "2027-01-01", "2027-12-31", "5", false)).await, "needs no allocation");

    // Thu 1 Oct to Mon 5 Oct: Friday is a holiday and the weekend is off, so two days.
    let app = |emp: Uuid, lt: &str, from: &str, to: &str| json!({"employee": emp.to_string(), "leave_type": lt, "from_date": from, "to_date": to, "reason": "family"});
    let a1 = t.ins(&me, "LeaveApplication", app(eid, &casual, "2026-10-01", "2026-10-05")).await;
    assert_eq!(dec(&a1["total_leave_days"]), n("2"));
    assert_eq!(dec(&a1["leave_balance"]), n("10"));
    assert_eq!(a1["leave_approver"], json!("boss@hrleave.test"), "defaults to the manager's user");
    assert_eq!(a1["status"], json!("Open"));
    assert_eq!(a1["employee_user"], json!("me@hrleave.test"));
    let notes = t.scalar_i64("select count(*) from notification where tenant_id = $1 and user_id = $2", boss.user).await;
    assert!(notes >= 1, "the approver is notified");
    forbidden(t.try_ins(&me, "LeaveApplication", app(mid, &casual, "2026-11-02", "2026-11-02")).await);
    // Employees cannot pick their approver; approvers cannot approve themselves.
    let mut pick = app(eid, &casual, "2026-11-09", "2026-11-09");
    pick["leave_approver"] = json!("other@hrleave.test");
    let picked = t.ins(&me, "LeaveApplication", pick).await;
    assert_eq!(picked["leave_approver"], json!("boss@hrleave.test"));
    t.k.delete(&me, "LeaveApplication", uid(&picked), None).await.expect("withdraw a draft");
    t.ins_submit(&hr, "LeaveAllocation", alloc(mid, &casual, "2026-01-01", "2026-12-31", "5", false)).await;
    let mut own = app(mid, &casual, "2026-11-10", "2026-11-10");
    own["leave_approver"] = json!("boss@hrleave.test");
    let own = t.ins(&boss, "LeaveApplication", own).await;
    refused(t.trans(&boss, "LeaveApplication", uid(&own), "Approve").await, "your own leave");
    refused(t.try_ins(&me, "LeaveApplication", app(eid, &casual, "2026-10-05", "2026-10-06")).await, "already applied");
    refused(t.try_ins(&me, "LeaveApplication", app(eid, &casual, "2026-10-03", "2026-10-04")).await, "nothing to apply for");
    // Half day.
    let mut half = app(eid, &casual, "2026-10-07", "2026-10-07");
    half["half_day"] = json!(true);
    let a2 = t.ins(&me, "LeaveApplication", half).await;
    assert_eq!(dec(&a2["total_leave_days"]), n("0.5"));
    assert_eq!(dec(&a2["leave_balance"]), n("8"), "10 less the 2 days pending");
    // Not enough sick leave (1 allocated, 2 asked).
    refused(t.try_ins(&me, "LeaveApplication", app(eid, &sick, "2026-10-12", "2026-10-13")).await, "insufficient leave balance");
    // Others cannot read it; the wrong approver cannot approve; the employee cannot approve.
    refused(t.k.get(&peer, "LeaveApplication", uid(&a1), false).await, "not found");
    assert!(t.list(&peer, "LeaveApplication", json!({})).await.is_empty());
    forbidden(t.trans(&other, "LeaveApplication", uid(&a1), "Approve").await);
    forbidden(t.trans(&me, "LeaveApplication", uid(&a1), "Approve").await);
    refused(t.k.submit(&hr, "LeaveApplication", uid(&a1), None).await, "workflow");

    let approved = t.trans(&boss, "LeaveApplication", uid(&a1), "Approve").await.expect("approve");
    assert_eq!(approved["workflow_state"], json!("Approved"));
    assert_eq!(t.get("LeaveApplication", uid(&a1)).await["status"], json!("Approved"));
    let att = t.list(&t.admin, "Attendance", json!({"employee": eid.to_string(), "docstatus": 1})).await;
    let mut days: Vec<&str> = att.iter().map(|a| a["attendance_date"].as_str().unwrap()).collect();
    days.sort();
    assert_eq!(days, vec!["2026-10-01", "2026-10-05"], "leave marked on working days only");
    assert!(att.iter().all(|a| a["status"] == json!("On Leave")));
    assert_eq!(t.list(&me, "Attendance", json!({})).await.len(), 2, "the employee sees their attendance");
    t.trans(&boss, "LeaveApplication", uid(&a2), "Approve").await.expect("approve half day");
    let hd = t.one("Attendance", json!({"employee": eid.to_string(), "attendance_date": "2026-10-07"})).await;
    assert_eq!(hd["status"], json!("Half Day"));

    let bal = t.report(&hr, "leave_balance", &[("as_of", "2026-10-29"), ("employee", &eid.to_string())]).await.expect("leave balance");
    let cas = row(&bal, "leave_type", "Casual Leave");
    assert_eq!((dec(&cas["allocated"]), dec(&cas["taken"]), dec(&cas["balance"])), (n("10"), n("2.5"), n("7.5")));
    let own = t.report(&me, "leave_balance", &[("as_of", "2026-10-29")]).await.expect("own balance");
    assert_eq!(own["rows"].as_array().unwrap().len(), 2, "only the employee's own allocations");

    // Cancelling approved leave gives the days back and clears its attendance.
    forbidden(t.trans(&other, "LeaveApplication", uid(&a1), "Cancel").await);
    t.trans(&boss, "LeaveApplication", uid(&a1), "Cancel").await.expect("cancel leave");
    assert_eq!(t.get("LeaveApplication", uid(&a1)).await["status"], json!("Cancelled"));
    assert_eq!(t.list(&t.admin, "Attendance", json!({"employee": eid.to_string(), "docstatus": 1})).await.len(), 1, "only the half day remains");
    let bal = t.report(&hr, "leave_balance", &[("as_of", "2026-10-29"), ("employee", &eid.to_string()), ("leave_type", &casual)]).await.unwrap();
    assert_eq!(dec(&bal["rows"][0]["balance"]), n("9.5"));
    let net: Decimal = t.list(&t.admin, "LeaveLedgerEntry", json!({"allocation": cas_alloc["id"]})).await.iter().map(|l| dec(&l["leaves"])).sum();
    assert_eq!(net, n("9.5"), "ledger: +10 −2 +2 −0.5");
    t.ins(&me, "LeaveApplication", app(eid, &casual, "2026-10-01", "2026-10-01")).await;

    // The ledger is written by the system only.
    forbidden(t.try_ins(&hr, "LeaveLedgerEntry", json!({"employee": eid.to_string(), "leave_type": casual})).await);
    refused(
        t.try_ins(
            &t.admin,
            "LeaveLedgerEntry",
            json!({"employee": eid.to_string(), "leave_type": casual, "transaction_type": "Leave Allocation",
            "transaction_id": "x", "leaves": "100", "from_date": "2026-01-01", "to_date": "2026-12-31"}),
        )
        .await,
        "system",
    );

    // Leave types that only apply after enough service.
    t.ins_submit(&hr, "LeaveAllocation", alloc(uid(&newbie), &privilege, "2026-01-01", "2026-12-31", "5", false)).await;
    refused(t.try_ins(&hr, "LeaveApplication", app(uid(&newbie), &privilege, "2026-10-19", "2026-10-19")).await, "after 90 working days");

    // Year-end: 2025 privilege leave partly used, expired, and carried into 2026.
    let p25 = t.ins_submit(&hr, "LeaveAllocation", alloc(eid, &privilege, "2025-01-01", "2025-12-31", "18", false)).await;
    let dec_leave = t.ins(&hr, "LeaveApplication", app(eid, &privilege, "2025-12-01", "2025-12-03")).await;
    assert_eq!(dec(&dec_leave["total_leave_days"]), n("3"));
    t.trans(&boss, "LeaveApplication", uid(&dec_leave), "Approve").await.expect("approve december leave");
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.expect("maintenance");
    let expired: Decimal =
        t.list(&t.admin, "LeaveLedgerEntry", json!({"allocation": p25["id"], "transaction_type": "Expiry"})).await.iter().map(|l| dec(&l["leaves"])).sum();
    assert_eq!(expired, n("-15"), "what was left of 2025 expired");
    // An allocation that ended recently with leaves left: the scheduler expires them.
    let today = chrono::Utc::now().date_naive();
    let (start, end) = ((today - chrono::Duration::days(100)).to_string(), (today - chrono::Duration::days(10)).to_string());
    let ended = t.ins_submit(&hr, "LeaveAllocation", alloc(uid(&pia), &sick, &start, &end, "5", false)).await;
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.expect("maintenance");
    let lapsed: Vec<Doc> = t.list(&t.admin, "LeaveLedgerEntry", json!({"allocation": ended["id"], "transaction_type": "Expiry"})).await;
    assert_eq!((lapsed.len(), lapsed.first().map(|l| dec(&l["leaves"]))), (1, Some(n("-5"))), "unused leave expires at the end");
    let p26 = t.ins_submit(&hr, "LeaveAllocation", alloc(eid, &privilege, "2026-01-01", "2026-12-31", "18", true)).await;
    assert_eq!((dec(&p26["unused_leaves"]), dec(&p26["total_leaves_allocated"])), (n("15"), n("33")), "15 carried forward");
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.expect("maintenance is idempotent");
    let bal = t.report(&hr, "leave_balance", &[("as_of", "2026-10-29"), ("employee", &eid.to_string()), ("leave_type", &privilege)]).await.unwrap();
    assert_eq!((dec(&bal["rows"][0]["carried_forward"]), dec(&bal["rows"][0]["balance"])), (n("15"), n("33")));

    // A leave type that may go negative.
    let comp_off = t.ins(&hr, "LeaveType", json!({"leave_type_name": "Comp Off", "allow_negative": true})).await;
    let co_id = comp_off["id"].as_str().unwrap().to_string();
    t.ins_submit(&hr, "LeaveAllocation", alloc(eid, &co_id, "2026-01-01", "2026-12-31", "1", false)).await;
    let neg = t.ins(&me, "LeaveApplication", app(eid, &co_id, "2026-10-26", "2026-10-27")).await;
    t.trans(&boss, "LeaveApplication", uid(&neg), "Approve").await.expect("overdraw comp off");

    // Leave without pay needs no allocation; HR managers approve when no approver is set.
    let unpaid = t.ins(&hr, "LeaveApplication", app(uid(&o), &lwp, "2026-09-21", "2026-09-22")).await;
    assert_eq!(unpaid["leave_approver"], Value::Null);
    forbidden(t.trans(&boss, "LeaveApplication", uid(&unpaid), "Approve").await);
    t.trans(&hr, "LeaveApplication", uid(&unpaid), "Approve").await.expect("HR approves");
    let lwp_entry = t.one("LeaveLedgerEntry", json!({"transaction_id": unpaid["id"]})).await;
    assert_eq!((lwp_entry["is_lwp"].clone(), dec(&lwp_entry["leaves"])), (json!(true), n("-2")));

    // Policies allocate in bulk, once.
    let policy = t
        .ins(&hr, "LeavePolicy", json!({"title": "Standard", "leave_policy_details": [{"leave_type": casual, "annual_allocation": "12"}, {"leave_type": sick, "annual_allocation": "6"}]}))
        .await;
    let params = json!({"from_date": "2027-01-01", "to_date": "2027-12-31", "employees": [eid.to_string(), mid.to_string()]});
    let first = t.act(&hr, "LeavePolicy", uid(&policy), "assign_allocations", params.clone()).await;
    assert_eq!((first["created"].clone(), first["skipped"].clone()), (json!(4), json!(0)));
    let again = t.act(&hr, "LeavePolicy", uid(&policy), "assign_allocations", params).await;
    assert_eq!((again["created"].clone(), again["skipped"].clone()), (json!(0), json!(4)));
}

// ───────────────────────────── attendance requests ─────────────────────────────

/// A missed check-in put right, and days worked from home: asked for by the employee, decided by
/// their approver, and written to attendance by the decision.
async fn attendance_request_scenario() {
    let t = T::new("hrareq").await;
    let hr = t.user("hr@hrareq.test", &["HR Manager"]).await;
    let boss = t.user("boss@hrareq.test", &["Employee", "Leave Approver"]).await;
    let other = t.user("other@hrareq.test", &["Employee", "Leave Approver"]).await;
    let me = t.user("me@hrareq.test", &["Employee"]).await;
    let m = t.employee("Maya", json!({"user": "boss@hrareq.test"})).await;
    let e = t.employee("Esha", json!({"user": "me@hrareq.test", "reports_to": m["id"]})).await;
    let (eid, mid) = (uid(&e), uid(&m));
    let ask = |reason: &str, from: &str, to: &str| json!({"employee": eid.to_string(), "reason": reason, "from_date": from, "to_date": to, "explanation": "Forgot to punch"});

    // Tuesday 6 October was marked absent for want of a check-in; she asks for it to be put right.
    t.ins_submit(&hr, "Attendance", json!({"employee": eid.to_string(), "attendance_date": "2026-10-06", "status": "Absent", "remarks": "No check-in"})).await;
    let mut fix = ask("Missed Check-in", "2026-10-06", "2026-10-06");
    fix["in_time"] = json!("09:05");
    fix["out_time"] = json!("18:10");
    let r1 = t.ins(&me, "AttendanceRequest", fix).await;
    assert_eq!(
        (r1["status"].clone(), r1["approver"].clone(), r1["employee_user"].clone()),
        (json!("Open"), json!("boss@hrareq.test"), json!("me@hrareq.test"))
    );
    let told = t.scalar_i64("select count(*) from notification where tenant_id = $1 and user_id = $2", boss.user).await;
    assert!(told >= 1, "the approver is told");
    // Employees cannot pick their approver, or ask for a colleague.
    let mut pick = ask("Work From Home", "2026-10-07", "2026-10-07");
    pick["approver"] = json!("other@hrareq.test");
    let picked = t.ins(&me, "AttendanceRequest", pick).await;
    assert_eq!(picked["approver"], json!("boss@hrareq.test"));
    t.k.delete(&me, "AttendanceRequest", uid(&picked), None).await.expect("withdraw a request");
    let mut colleague = ask("Work From Home", "2026-10-07", "2026-10-07");
    colleague["employee"] = json!(mid.to_string());
    forbidden(t.try_ins(&me, "AttendanceRequest", colleague).await);

    // What cannot be asked for.
    refused(t.try_ins(&me, "AttendanceRequest", ask("Missed Check-in", "2099-01-05", "2099-01-05")).await, "future");
    refused(t.try_ins(&me, "AttendanceRequest", ask("Work From Home", "2026-10-03", "2026-10-04")).await, "holiday or weekly off");
    refused(t.try_ins(&me, "AttendanceRequest", ask("Work From Home", "2026-08-01", "2026-09-30")).await, "at most 31 days");
    refused(t.try_ins(&me, "AttendanceRequest", ask("Missed Check-in", "2026-10-06", "2026-10-06")).await, "already asked");
    let mut timed = ask("Work From Home", "2026-10-07", "2026-10-08");
    timed["in_time"] = json!("09:00");
    refused(t.try_ins(&me, "AttendanceRequest", timed).await, "single day");
    let mut backwards = ask("Missed Check-in", "2026-10-07", "2026-10-07");
    backwards["in_time"] = json!("18:00");
    backwards["out_time"] = json!("09:00");
    refused(t.try_ins(&me, "AttendanceRequest", backwards).await, "after the time came in");
    let mut sloppy = ask("Missed Check-in", "2026-10-07", "2026-10-07");
    sloppy["in_time"] = json!("9am");
    refused(t.try_ins(&me, "AttendanceRequest", sloppy).await, "09:00");
    let casual = t.one("LeaveType", json!({"leave_type_name": "Casual Leave"})).await["id"].as_str().unwrap().to_string();
    t.ins_submit(
        &hr,
        "LeaveAllocation",
        json!({"employee": eid.to_string(), "leave_type": casual, "from_date": "2026-01-01", "to_date": "2026-12-31", "new_leaves_allocated": "5"}),
    )
    .await;
    let leave =
        t.ins(&me, "LeaveApplication", json!({"employee": eid.to_string(), "leave_type": casual, "from_date": "2026-10-08", "to_date": "2026-10-08"})).await;
    t.trans(&boss, "LeaveApplication", uid(&leave), "Approve").await.expect("approve leave");
    refused(t.try_ins(&me, "AttendanceRequest", ask("Work From Home", "2026-10-08", "2026-10-09")).await, "is on leave");

    // Only the approver (or an HR manager) decides.
    forbidden(t.trans(&me, "AttendanceRequest", uid(&r1), "Approve").await);
    forbidden(t.trans(&other, "AttendanceRequest", uid(&r1), "Approve").await);
    let done = t.trans(&boss, "AttendanceRequest", uid(&r1), "Approve").await.expect("approve");
    assert_eq!(done["workflow_state"], json!("Approved"));
    assert_eq!(t.get("AttendanceRequest", uid(&r1)).await["status"], json!("Approved"));
    let day = t.list(&t.admin, "Attendance", json!({"employee": eid.to_string(), "attendance_date": "2026-10-06"})).await;
    let live: Vec<&Doc> = day.iter().filter(|a| a["docstatus"].as_i64() == Some(1)).collect();
    assert_eq!(live.len(), 1, "one live mark for the day: {day:?}");
    assert_eq!((live[0]["status"].clone(), live[0]["attendance_request"].clone()), (json!("Present"), r1["id"].clone()));
    assert_eq!(dec(&live[0]["working_hours"]), n("9.08"), "09:05 to 18:10");
    assert!(!live[0]["in_time"].is_null() && !live[0]["out_time"].is_null());
    assert!(day.iter().any(|a| a["docstatus"].as_i64() == Some(2) && a["status"] == json!("Absent")), "the absent mark was cancelled, not kept beside it");
    assert!(t.scalar_i64("select count(*) from notification where tenant_id = $1 and user_id = $2", me.user).await >= 1, "the employee is told");

    // A week at home: the weekend is off.
    let wfh = t.ins(&me, "AttendanceRequest", ask("Work From Home", "2026-10-12", "2026-10-18")).await;
    t.trans(&boss, "AttendanceRequest", uid(&wfh), "Approve").await.expect("approve a week at home");
    let week = t.list(&t.admin, "Attendance", json!({"employee": eid.to_string(), "attendance_request": wfh["id"], "docstatus": 1})).await;
    let mut dates: Vec<&str> = week.iter().map(|a| a["attendance_date"].as_str().unwrap()).collect();
    dates.sort();
    assert_eq!(dates, ["2026-10-12", "2026-10-13", "2026-10-14", "2026-10-15", "2026-10-16"]);
    assert!(week.iter().all(|a| a["status"] == json!("Work From Home")));
    // Cancelling it takes the marks off.
    t.trans(&boss, "AttendanceRequest", uid(&wfh), "Cancel").await.expect("cancel");
    assert_eq!(t.get("AttendanceRequest", uid(&wfh)).await["status"], json!("Cancelled"));
    assert!(t.list(&t.admin, "Attendance", json!({"employee": eid.to_string(), "attendance_request": wfh["id"], "docstatus": 1})).await.is_empty());

    // A half day; a refusal marks nothing and does not stand in the way of asking again.
    let mut half = ask("Missed Check-in", "2026-10-21", "2026-10-21");
    half["half_day"] = json!(true);
    let half = t.ins(&me, "AttendanceRequest", half).await;
    t.trans(&boss, "AttendanceRequest", uid(&half), "Approve").await.expect("approve half day");
    assert_eq!(t.one("Attendance", json!({"employee": eid.to_string(), "attendance_date": "2026-10-21", "docstatus": 1})).await["status"], json!("Half Day"));
    let no = t.ins(&me, "AttendanceRequest", ask("On Duty", "2026-10-20", "2026-10-20")).await;
    t.trans(&boss, "AttendanceRequest", uid(&no), "Reject").await.expect("reject");
    assert_eq!(t.get("AttendanceRequest", uid(&no)).await["status"], json!("Rejected"));
    assert!(t.list(&t.admin, "Attendance", json!({"employee": eid.to_string(), "attendance_date": "2026-10-20"})).await.is_empty());
    t.ins(&me, "AttendanceRequest", ask("On Duty", "2026-10-20", "2026-10-20")).await;
}

// ───────────────────────────── leave accrual ─────────────────────────────

/// A policy line that accrues grants a share at the start of each month: opening the year's
/// allocation, then topping it up; counting what was granted so that running again changes
/// nothing; leaving alone what was allocated by hand; and running by itself in the upkeep.
async fn accrual_scenario() {
    let t = T::new("hraccrue").await;
    let hr = t.user("hr@hraccrue.test", &["HR Manager"]).await;
    let lt = |name: &str| {
        let t = &t;
        let name = name.to_string();
        async move { t.one("LeaveType", json!({"leave_type_name": name})).await["id"].as_str().unwrap().to_string() }
    };
    let (casual, sick) = (lt("Casual Leave").await, lt("Sick Leave").await);
    let policy = t
        .ins(
            &hr,
            "LeavePolicy",
            json!({"title": "Monthly", "year_starts": "January",
            "leave_policy_details": [{"leave_type": casual, "annual_allocation": "12", "accrual": "Monthly"}, {"leave_type": sick, "annual_allocation": "6"}]}),
        )
        .await;
    let on_policy = |first: &str, joined: &str| json!({"first_name": first, "date_of_joining": joined, "leave_policy": policy["id"]});
    let ann = t.employee("Ann", on_policy("Ann", "2024-06-01")).await;
    let ben = t.employee("Ben", on_policy("Ben", "2025-04-15")).await;
    let cy = t.employee("Cy", on_policy("Cy", "2024-06-01")).await;
    t.employee("Dee", json!({})).await;
    t.ins_submit(
        &hr,
        "LeaveAllocation",
        json!({"employee": cy["id"], "leave_type": casual, "from_date": "2025-01-01", "to_date": "2025-12-31", "new_leaves_allocated": "12"}),
    )
    .await;

    // By 15 March three shares have begun. Ann has none yet, Ben has not joined, and Cy's leave was
    // allocated by hand.
    let first = t.act(&hr, "LeavePolicy", uid(&policy), "accrue", json!({"on": "2025-03-15"})).await;
    assert_eq!((first["granted"].clone(), first["skipped"].clone()), (json!(1), json!(1)), "{first}");
    let of = |emp: &Doc| {
        let (t, emp, casual) = (&t, emp["id"].clone(), casual.clone());
        async move { t.list(&t.admin, "LeaveAllocation", json!({"employee": emp, "leave_type": casual, "from_date": "2025-01-01"})).await }
    };
    let anns = of(&ann).await;
    assert_eq!(anns.len(), 1);
    let ann_alloc = &anns[0];
    assert_eq!(
        (ann_alloc["to_date"].clone(), ann_alloc["leave_policy"].clone(), ann_alloc["docstatus"].as_i64()),
        (json!("2025-12-31"), policy["id"].clone(), Some(1))
    );
    assert_eq!(dec(&ann_alloc["total_leaves_allocated"]), n("3"));
    assert!(of(&ben).await.is_empty(), "not yet joined");
    let cys = of(&cy).await;
    assert_eq!((cys.len(), dec(&cys[0]["total_leaves_allocated"])), (1, n("12")), "allocated by hand, and left as it was");
    let again = t.act(&hr, "LeavePolicy", uid(&policy), "accrue", json!({"on": "2025-03-15"})).await;
    assert_eq!(again["granted"], json!(0), "what was granted is counted first");

    // Two months on, Ann is topped up (the allocation and the ledger agree) and Ben, who joined in
    // the middle of April, has his first share, for May.
    let may = t.act(&hr, "LeavePolicy", uid(&policy), "accrue", json!({"on": "2025-05-01"})).await;
    assert_eq!(may["granted"], json!(2), "{may}");
    let ann_alloc = t.get("LeaveAllocation", uid(ann_alloc)).await;
    assert_eq!((dec(&ann_alloc["new_leaves_allocated"]), dec(&ann_alloc["total_leaves_allocated"])), (n("5"), n("5")));
    let ledger: Decimal = t.list(&t.admin, "LeaveLedgerEntry", json!({"allocation": ann_alloc["id"]})).await.iter().map(|l| dec(&l["leaves"])).sum();
    assert_eq!(ledger, n("5"));
    assert_eq!(dec(&of(&ben).await[0]["total_leaves_allocated"]), n("1"));
    // What has accrued is what can be asked for.
    let leave = |from: &str, to: &str| json!({"employee": ann["id"], "leave_type": casual, "from_date": from, "to_date": to});
    t.ins(&hr, "LeaveApplication", leave("2025-05-05", "2025-05-07")).await;
    refused(t.try_ins(&hr, "LeaveApplication", leave("2025-05-12", "2025-05-14")).await, "insufficient leave balance");

    // By the year's end it adds up to the year's amount, and not more than one allocation may hold.
    t.act(&hr, "LeavePolicy", uid(&policy), "accrue", json!({"on": "2025-12-31"})).await;
    assert_eq!(dec(&t.get("LeaveAllocation", uid(&ann_alloc)).await["total_leaves_allocated"]), n("12"));
    assert_eq!(dec(&of(&ben).await[0]["total_leaves_allocated"]), n("8"), "May to December");
    // The sick leave line does not accrue: it waits for Allocate Leaves.
    assert!(t.list(&t.admin, "LeaveAllocation", json!({"employee": ann["id"], "leave_type": sick})).await.is_empty());

    // The upkeep does the same by itself, for the year it is in.
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.expect("maintenance");
    let today: String = {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        sqlx::query_scalar("select to_char(now() at time zone 'Asia/Kolkata', 'YYYY-MM-DD')").fetch_one(&mut *tx).await.unwrap()
    };
    let (year, month) = (&today[..4], today[5..7].parse::<i64>().unwrap());
    let now = t.list(&t.admin, "LeaveAllocation", json!({"employee": ann["id"], "leave_type": casual, "from_date": format!("{year}-01-01")})).await;
    assert_eq!(now.len(), 1, "this year's allocation was opened");
    assert_eq!(
        (dec(&now[0]["total_leaves_allocated"]), now[0]["leave_policy"].clone()),
        (Decimal::from(month), policy["id"].clone()),
        "a share for each month so far"
    );
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.expect("maintenance again");
    assert_eq!(t.list(&t.admin, "LeaveAllocation", json!({"employee": ann["id"], "leave_type": casual, "from_date": format!("{year}-01-01")})).await.len(), 1);
    // That today's run is done is a fact on the policy, where every replica reads it: the day and how many had it.
    let marked = t.get("LeavePolicy", uid(&policy)).await;
    assert_eq!((marked.get("accrued_on").cloned(), marked.get("accrued_people").cloned()), (Some(json!(today)), Some(json!(3))), "{marked:?}");

    // When a run is due (here Ann's shares taken off her ledger, and the mark cleared), two replicas at once run it
    // once: the second waits for the first's mark, finds it, and the shares are granted again once.
    let ann_now = uid(&now[0]);
    let granted = |t: &T| {
        let (k, tenant) = (t.k.clone(), t.tenant);
        async move {
            let mut tx = k.db.tenant_tx(tenant).await.unwrap();
            let sum: Decimal = sqlx::query_scalar("select coalesce(sum(leaves), 0) from e_leave_ledger_entry where tenant_id = $1 and allocation = $2")
                .bind(tenant)
                .bind(ann_now)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            sum
        }
    };
    let before = granted(&t).await;
    {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        sqlx::query(
            "delete from e_leave_ledger_entry where tenant_id = $1 and allocation = $2 and transaction_type = 'Leave Allocation' and not is_carry_forward",
        )
        .bind(t.tenant)
        .bind(ann_now)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query("update e_leave_policy set accrued_on = null where tenant_id = $1 and id = $2")
            .bind(t.tenant)
            .bind(uid(&policy))
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    assert!(granted(&t).await < before, "shares are due again");
    let (a, b) = tokio::join!(ferrum_app_hr::upkeep(&t.k, t.tenant), ferrum_app_hr::upkeep(&t.k, t.tenant));
    a.expect("one replica");
    b.expect("another");
    assert_eq!(granted(&t).await, before, "granted once, by one of them");
    assert_eq!(t.get("LeavePolicy", uid(&policy)).await.get("accrued_on"), Some(&json!(today)));
}

// ───────────────────────────── the screens' endpoints ─────────────────────────────

/// A call to HR's endpoints as `who` (`/api/app/hr/{path}`), or as the public (`/api/site/{workspace}/hr/{path}`).
async fn call(t: &T, who: Option<&Ctx>, method: &str, path: &str, query: &[(&str, &str)], body: Value) -> ferrum_kernel::Result<Value> {
    let site = t.k.hooks.site("hr").expect("HR's endpoints").clone();
    let req = ferrum_kernel::SiteRequest {
        tenant: t.tenant,
        user: who.cloned(),
        method: method.into(),
        path: format!("/{path}"),
        query: query.iter().map(|(k, v)| (k.to_string(), json!(v))).collect(),
        headers: Default::default(),
        body: if body.is_null() { vec![] } else { body.to_string().into_bytes() },
        client_ip: "203.0.113.7".into(),
    };
    let r = site.handle(&t.k, req).await?;
    Ok(serde_json::from_slice(&r.body).unwrap())
}

/// What a manager's approvals page and a team's calendar are drawn from: the requests routed to
/// the manager, with what a decision needs beside each; who is away, and when; the directory, with
/// what each person may see; and the careers page anyone may open.
async fn site_scenario() {
    let t = T::new("hrsite").await;
    let hr = t.user("hr@hrsite.test", &["HR Manager"]).await;
    let boss = t.user("boss@hrsite.test", &["Employee", "Leave Approver", "Expense Approver"]).await;
    let me = t.user("me@hrsite.test", &["Employee"]).await;
    let omar_user = t.user("omar@hrsite.test", &["Employee"]).await;
    let support = t.ins(&hr, "Department", json!({"department_name": "Support", "company": t.c()})).await;
    let team = json!({"department": support["id"], "company": t.c()});
    let with = |extra: Value| {
        let mut v = obj(team.clone());
        v.extend(obj(extra));
        Value::Object(v)
    };
    let m = t.employee("Maya", with(json!({"user": "boss@hrsite.test"}))).await;
    let e = t.employee("Esha", with(json!({"user": "me@hrsite.test", "reports_to": m["id"]}))).await;
    let o = t
        .employee("Omar", with(json!({"user": "omar@hrsite.test", "reports_to": m["id"], "cell_number": "+919845012345", "company_email": "omar@work.test"})))
        .await;
    t.employee("Neel", with(json!({"reports_to": m["id"]}))).await;
    t.employee("Zed", json!({})).await;
    let casual = t.one("LeaveType", json!({"leave_type_name": "Casual Leave"})).await["id"].as_str().unwrap().to_string();
    for emp in [&e, &o] {
        t.ins_submit(
            &hr,
            "LeaveAllocation",
            json!({"employee": emp["id"], "leave_type": casual, "from_date": "2026-01-01", "to_date": "2026-12-31", "new_leaves_allocated": "10"}),
        )
        .await;
    }
    let leave =
        |emp: &Doc, from: &str, to: &str| json!({"employee": emp["id"], "leave_type": casual, "from_date": from, "to_date": to, "reason": "Family wedding"});
    // Omar will be off on the 13th; Esha asks for the 12th to the 14th, and for a day at home.
    let omars = t.ins(&omar_user, "LeaveApplication", leave(&o, "2026-10-13", "2026-10-13")).await;
    t.trans(&boss, "LeaveApplication", uid(&omars), "Approve").await.expect("approve Omar's leave");
    let eshas = t.ins(&me, "LeaveApplication", leave(&e, "2026-10-12", "2026-10-14")).await;
    t.ins(&hr, "EmployeeCheckin", json!({"employee": e["id"], "log_type": "IN", "log_time": "2026-10-15T09:40:00+05:30"})).await;
    let wfh = t
        .ins(&me, "AttendanceRequest", json!({"employee": e["id"], "reason": "Missed Check-in", "from_date": "2026-10-15", "to_date": "2026-10-15", "explanation": "Left without punching out"}))
        .await;
    let travel = t.one("ExpenseClaimType", json!({"expense_type": "Travel"})).await;
    let claim = t
        .ins(&me, "ExpenseClaim", json!({"employee": e["id"], "posting_date": "2026-10-16", "expenses": [{"expense_date": "2026-10-15", "expense_type": travel["id"], "amount": "1200", "description": "Cab to the client"}]}))
        .await;

    // The manager's page: all three, oldest first, with what a decision needs.
    let inbox = call(&t, Some(&boss), "GET", "inbox", &[], Value::Null).await.expect("inbox");
    let items = inbox["items"].as_array().unwrap();
    let kinds: Vec<&str> = items.iter().map(|i| i["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds.len(), 3, "{inbox}");
    for kind in ["leave", "attendance", "expense"] {
        assert!(kinds.contains(&kind), "{kind} in {kinds:?}");
    }
    let waiting: Vec<&str> = items.iter().map(|i| i["waiting_since"].as_str().unwrap()).collect();
    assert!(waiting.windows(2).all(|w| w[0] <= w[1]), "oldest first: {waiting:?}");
    let pick = |kind: &str| items.iter().find(|i| i["kind"] == json!(kind)).unwrap();
    let l = pick("leave");
    assert_eq!((l["id"].clone(), l["employee"]["name"].clone(), l["reason"].clone()), (eshas["id"].clone(), json!("Esha Test"), json!("Family wedding")));
    assert_eq!((l["summary"]["leave_type"].clone(), dec(&l["summary"]["days"])), (json!("Casual Leave"), n("3")));
    assert_eq!((dec(&l["context"]["balance_before"]), dec(&l["context"]["balance_after"])), (n("10"), n("7")), "what is left once it is granted");
    let team_away = &l["context"]["team"];
    assert_eq!((team_away["label"].clone(), team_away["size"].clone(), team_away["away_count"].clone()), (json!("Support"), json!(4), json!(1)), "{team_away}");
    assert_eq!(team_away["away"][0]["name"], json!("Omar Test"));
    let a = pick("attendance");
    assert_eq!((a["id"].clone(), a["summary"]["reason"].clone()), (wfh["id"].clone(), json!("Missed Check-in")));
    assert_eq!(a["context"]["punches"][0]["at"], json!("2026-10-15T09:40"), "the punch, on the clock the tenant keeps");
    let x = pick("expense");
    assert_eq!((x["id"].clone(), x["summary"]["lines"][0]["type"].clone(), dec(&x["summary"]["claimed"])), (claim["id"].clone(), json!("Travel"), n("1200")));
    // Each is the approver's alone to see; nothing is waiting for the one who asked, and the page is for signed-in people.
    assert!(call(&t, Some(&me), "GET", "inbox", &[], Value::Null).await.unwrap()["items"].as_array().unwrap().is_empty());
    assert!(matches!(call(&t, None, "GET", "inbox", &[], Value::Null).await, Err(Error::Unauthorized(_))));
    // Home's My work lists them without the detail.
    let work = call(&t, Some(&boss), "GET", "work", &[], Value::Null).await.expect("work");
    assert_eq!(work["items"].as_array().unwrap().len(), 3);
    assert_eq!(work["items"][0]["url"], json!("/people/approvals"));
    // A decision, on the version the page showed, takes the request off the page; on an older one it is refused.
    assert!(items.iter().all(|i| i["version"].as_i64().is_some()), "every card carries the version it was read at");
    refused(t.k.transition(&boss, "LeaveApplication", uid(&eshas), "Approve", l["version"].as_i64().map(|v| v - 1)).await, "changed");
    t.k.transition(&boss, "LeaveApplication", uid(&eshas), "Approve", l["version"].as_i64()).await.expect("approve");
    let after = call(&t, Some(&boss), "GET", "inbox", &[], Value::Null).await.unwrap();
    assert_eq!(after["items"].as_array().unwrap().len(), 2);

    // The team calendar: Esha sees her team's approved leave (not the type), the holiday and the weekly offs.
    let month = [("from", "2026-10-01"), ("to", "2026-10-31")];
    let cal = call(&t, Some(&me), "GET", "calendar", &month, Value::Null).await.expect("calendar");
    assert_eq!((cal["scope"].clone(), cal["everyone_allowed"].clone(), cal["size"].clone()), (json!("team"), json!(false), json!(4)), "{cal}");
    let away: Vec<(&str, &str)> = cal["away"].as_array().unwrap().iter().map(|a| (a["name"].as_str().unwrap(), a["from_date"].as_str().unwrap())).collect();
    assert_eq!(away, vec![("Esha Test", "2026-10-12"), ("Omar Test", "2026-10-13")]);
    assert!(cal["away"][0]["leave_type"].is_null(), "colleagues' leave types are theirs");
    let holidays = cal["holidays"].as_array().unwrap();
    assert!(holidays.iter().any(|h| h["date"] == json!("2026-10-02") && h["name"] == json!("Gandhi Jayanti") && h["weekly_off"] == json!(false)));
    assert!(holidays.iter().any(|h| h["date"] == json!("2026-10-03") && h["weekly_off"] == json!(true)));
    let all = call(&t, Some(&me), "GET", "calendar", &[("from", "2026-10-01"), ("to", "2026-10-31"), ("scope", "all")], Value::Null).await.unwrap();
    assert_eq!(all["scope"], json!("team"), "everyone is for those who may see everyone");
    let hr_cal = call(&t, Some(&hr), "GET", "calendar", &[("from", "2026-10-01"), ("to", "2026-10-31"), ("scope", "all")], Value::Null).await.unwrap();
    assert_eq!((hr_cal["scope"].clone(), hr_cal["size"].clone(), hr_cal["away"].as_array().unwrap().len()), (json!("all"), json!(5), 2));
    assert_eq!(hr_cal["away"][0]["leave_type"], json!("Casual Leave"));
    assert!(
        call(&t, Some(&me), "GET", "calendar", &[("from", "2026-01-01"), ("to", "2026-12-31")], Value::Null).await.is_err(),
        "a year at a time is too much"
    );

    // The directory: everyone's name, role and work email; phone numbers only for those who see every employee.
    let dir = call(&t, Some(&me), "GET", "directory", &[], Value::Null).await.expect("directory");
    assert_eq!((dir["people"].as_array().unwrap().len(), dir["detail"].clone()), (5, json!(false)));
    let omar = dir["people"].as_array().unwrap().iter().find(|p| p["name"] == json!("Omar Test")).unwrap();
    assert_eq!((omar["manager"].clone(), omar["department"].clone(), omar["email"].clone()), (m["id"].clone(), json!("Support"), json!("omar@work.test")));
    assert!(omar["phone"].is_null());
    let full = call(&t, Some(&hr), "GET", "directory", &[], Value::Null).await.unwrap();
    assert_eq!(full["people"].as_array().unwrap().iter().find(|p| p["name"] == json!("Omar Test")).unwrap()["phone"], json!("+919845012345"));

    // Careers: only what is published and open; an application from anyone, once.
    let engineer = t.ins(&hr, "Designation", json!({"designation_name": "Engineer"})).await;
    let post = |title: &str, extra: Value| {
        let mut v = obj(
            json!({"job_title": title, "designation": engineer["id"], "company": t.c(), "department": support["id"], "description": "Help **people** with their printers."}),
        );
        v.extend(obj(extra));
        t.ins(&hr, "JobOpening", Value::Object(v))
    };
    let open = post("Support Engineer", json!({"publish": true})).await;
    post("Quiet search", json!({"publish": false})).await;
    post("Last week's", json!({"publish": true, "closes_on": "2026-01-31"})).await;
    let list = call(&t, None, "GET", "careers", &[], Value::Null).await.expect("careers");
    let openings = list["openings"].as_array().unwrap();
    assert_eq!(openings.len(), 1, "{list}");
    assert_eq!(
        (openings[0]["title"].clone(), openings[0]["department"].clone(), openings[0]["company"].clone()),
        (json!("Support Engineer"), json!("Support"), json!("hrsite Pvt Ltd"))
    );
    assert!(openings[0]["description"].is_null(), "the list leaves the description to the opening");
    let one = call(&t, None, "GET", &format!("careers/{}", open["id"].as_str().unwrap()), &[], Value::Null).await.expect("one opening");
    assert_eq!(one["description"], json!("Help **people** with their printers."));
    let hidden = t.one("JobOpening", json!({"job_title": "Quiet search"})).await;
    assert!(matches!(call(&t, None, "GET", &format!("careers/{}", hidden["id"].as_str().unwrap()), &[], Value::Null).await, Err(Error::NotFound(_))));
    let apply = format!("careers/{}/apply", open["id"].as_str().unwrap());
    let form = json!({"name": "  Asha Rao ", "email": "Asha.Rao@Example.com", "phone": "+91 98450 12345", "cover_letter": "I like printers.", "resume_link": "https://example.com/asha.pdf"});
    assert_eq!(call(&t, None, "POST", &apply, &[], form.clone()).await.expect("apply")["received"], json!(true));
    let applicant = t.one("JobApplicant", json!({"job_opening": open["id"]})).await;
    assert_eq!(
        (applicant["applicant_name"].clone(), applicant["email_id"].clone(), applicant["source"].clone(), applicant["status"].clone()),
        (json!("Asha Rao"), json!("asha.rao@example.com"), json!("Website Listing"), json!("Open"))
    );
    // Once for each opening, in whatever case; the second time is thanked and says nothing about the first.
    assert_eq!(call(&t, None, "POST", &apply, &[], form.clone()).await.expect("again")["received"], json!(true));
    let mut shouty = form.clone();
    shouty["email"] = json!("ASHA.RAO@EXAMPLE.COM");
    assert_eq!(call(&t, None, "POST", &apply, &[], shouty).await.expect("shouting")["received"], json!(true));
    assert_eq!(t.list(&t.admin, "JobApplicant", json!({"job_opening": open["id"]})).await.len(), 1);
    let mut phone = form.clone();
    phone["email"] = json!("pia@example.com");
    phone["phone"] = json!("call me");
    refused(call(&t, None, "POST", &apply, &[], phone).await, "phone: ");
    let mut bad = form.clone();
    bad["email"] = json!("not an address");
    refused(call(&t, None, "POST", &apply, &[], bad).await, "email");
    let mut link = form.clone();
    link["email"] = json!("ravi@example.com");
    link["resume_link"] = json!("javascript:alert(1)");
    refused(call(&t, None, "POST", &apply, &[], link).await, "https");
    let mut bot = form.clone();
    bot["email"] = json!("bot@example.com");
    bot["website"] = json!("http://spam.test");
    call(&t, None, "POST", &apply, &[], bot).await.expect("a program is thanked");
    assert_eq!(t.list(&t.admin, "JobApplicant", json!({"job_opening": open["id"]})).await.len(), 1, "and kept out");
    let hidden_apply = format!("careers/{}/apply", hidden["id"].as_str().unwrap());
    assert!(matches!(call(&t, None, "POST", &hidden_apply, &[], form).await, Err(Error::NotFound(_))), "nobody applies to what is not published");
}

// ───────────────────────────── attendance ─────────────────────────────

async fn attendance_scenario() {
    let t = T::new("hratt").await;
    let hr = t.user("hr@hratt.test", &["HR Manager"]).await;
    let device = t.user("device@hratt.test", &["Attendance Device"]).await;
    let alice = t.user("alice@hratt.test", &["Employee"]).await;
    let sync = "2026-09-07T23:00:00+05:30";
    let general = t
        .ins(
            &hr,
            "ShiftType",
            json!({"shift_name": "General", "start_time": "09:00", "end_time": "18:00", "late_entry_grace_period": 15,
            "early_exit_grace_period": 10, "working_hours_threshold_for_half_day": "6", "working_hours_threshold_for_absent": "3",
            "enable_auto_attendance": true, "process_attendance_after": "2026-09-01", "last_sync_of_checkin": sync}),
        )
        .await;
    assert_eq!(general["is_overnight"], json!(false));
    let night = t
        .ins(
            &hr,
            "ShiftType",
            json!({"shift_name": "Night", "start_time": "22:00", "end_time": "06:00", "enable_auto_attendance": true,
            "process_attendance_after": "2026-09-01", "last_sync_of_checkin": sync}),
        )
        .await;
    assert_eq!(night["is_overnight"], json!(true));
    refused(t.try_ins(&hr, "ShiftType", json!({"shift_name": "Bad", "start_time": "9am", "end_time": "18:00"})).await, "09:00");
    let a = t.employee("Alice", json!({"default_shift": general["id"], "user": "alice@hratt.test", "attendance_device_id": "A-01"})).await;
    let b = t.employee("Bob", json!({"default_shift": general["id"]})).await;
    let c = t.employee("Chen", json!({})).await;
    let d = t.employee("Dev", json!({"default_shift": general["id"]})).await;
    let assign = json!({"employee": c["id"], "shift_type": night["id"], "start_date": "2026-09-01", "end_date": "2026-09-30"});
    t.ins_submit(&hr, "ShiftAssignment", assign.clone()).await;
    let mut overlapping = assign.clone();
    overlapping["start_date"] = json!("2026-09-15");
    refused(t.try_ins(&hr, "ShiftAssignment", overlapping).await, "overlaps shift assignment");

    // Punches (devices know Alice by her device id).
    t.ins(&device, "EmployeeCheckin", json!({"employee_device_id": "A-01", "log_type": "IN", "log_time": "2026-09-01T09:05:00+05:30", "device_id": "Gate 1"}))
        .await;
    refused(t.try_ins(&device, "EmployeeCheckin", json!({"employee_device_id": "ZZ", "log_time": "2026-09-01T09:05:00+05:30"})).await, "no employee");
    let punch = |emp: &Doc, ty: &str, at: &str| json!({"employee": emp["id"], "log_type": ty, "log_time": at});
    // S13-A2 (the lead, 2 Dec): "the seven-day check-in rule applies to every caller, screens and the API alike (one path
    // for people and agents)": a September punch is HR's to record now, no longer Alice's own.
    let a_out = t.ins(&hr, "EmployeeCheckin", punch(&a, "OUT", "2026-09-01T18:02:00+05:30")).await;
    forbidden(t.try_ins(&alice, "EmployeeCheckin", punch(&b, "IN", "2026-09-01T09:00:00+05:30")).await);
    for p in [
        punch(&a, "IN", "2026-09-02T09:00:00+05:30"),
        punch(&a, "OUT", "2026-09-02T14:00:00+05:30"),
        punch(&b, "IN", "2026-09-01T09:20:00+05:30"),
        punch(&b, "OUT", "2026-09-01T17:40:00+05:30"),
        punch(&b, "IN", "2026-09-02T09:00:00+05:30"),
        punch(&b, "OUT", "2026-09-02T11:00:00+05:30"),
        punch(&c, "IN", "2026-09-01T22:05:00+05:30"),
        punch(&c, "OUT", "2026-09-02T06:00:00+05:30"),
    ] {
        t.ins(&hr, "EmployeeCheckin", p).await;
    }
    refused(t.try_ins(&hr, "EmployeeCheckin", punch(&b, "IN", "2026-09-02T09:00:00+05:30")).await, "already has this Employee and Log Time");

    let res = t.act(&hr, "ShiftType", uid(&general), "mark_attendance", json!({"up_to": "2026-09-04"})).await;
    assert_eq!((res["marked"].clone(), res["absent"].clone()), (json!(3), json!(9)), "{res}");
    let att = |emp: &Doc, day: &str| {
        let t = &t;
        let (emp, day) = (emp["id"].as_str().unwrap().to_string(), day.to_string());
        async move { t.one("Attendance", json!({"employee": emp, "attendance_date": day})).await }
    };
    let a1 = att(&a, "2026-09-01").await;
    assert_eq!(
        (a1["status"].clone(), dec(&a1["working_hours"]), a1["late_entry"].clone(), a1["early_exit"].clone()),
        (json!("Present"), n("8.95"), json!(false), json!(false))
    );
    assert_eq!(a1["in_time"], json!("2026-09-01T03:35:00.000Z"), "stored in UTC");
    let b1 = att(&b, "2026-09-01").await;
    assert_eq!(
        (b1["status"].clone(), dec(&b1["working_hours"]), b1["late_entry"].clone(), b1["early_exit"].clone()),
        (json!("Present"), n("8.33"), json!(true), json!(true))
    );
    assert_eq!(att(&a, "2026-09-02").await["status"], json!("Half Day"));
    assert_eq!(att(&b, "2026-09-02").await["status"], json!("Absent"));
    assert_eq!(att(&d, "2026-09-03").await["status"], json!("Absent"), "no punches on a working day");
    assert_eq!(t.get("EmployeeCheckin", uid(&a_out)).await["attendance"], a1["id"], "punches link to their attendance");

    let res = t.act(&hr, "ShiftType", uid(&night), "mark_attendance", json!({"up_to": "2026-09-04"})).await;
    assert_eq!((res["marked"].clone(), res["absent"].clone()), (json!(1), json!(3)), "{res}");
    let c1 = att(&c, "2026-09-01").await;
    assert_eq!(
        (c1["status"].clone(), dec(&c1["working_hours"]), c1["late_entry"].clone()),
        (json!("Present"), n("7.92"), json!(true)),
        "overnight shift, in after 22:00"
    );

    // The scheduler continues up to the last device sync, skipping the weekend.
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.expect("maintenance");
    assert_eq!(att(&d, "2026-09-07").await["status"], json!("Absent"));
    assert!(t.list(&t.admin, "Attendance", json!({"employee": d["id"], "attendance_date": "2026-09-05"})).await.is_empty(), "weekly off");
    assert_eq!(t.get("ShiftType", uid(&general)).await["last_processed_date"], json!("2026-09-07"));
    assert_eq!(t.get("ShiftType", uid(&night)).await["last_processed_date"], json!("2026-09-06"), "the night of the 7th ends after the last sync");
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.expect("maintenance again");
    assert_eq!(t.list(&t.admin, "Attendance", json!({"employee": d["id"]})).await.len(), 5, "idempotent: 1-4 and 7 September");

    // Refusals: duplicates, the future, editing a used punch.
    refused(t.try_ins(&hr, "Attendance", json!({"employee": a["id"], "attendance_date": "2026-09-01", "status": "Present"})).await, "already exists");
    refused(t.try_ins(&hr, "Attendance", json!({"employee": a["id"], "attendance_date": "2027-01-04", "status": "Present"})).await, "future");
    refused(t.k.delete(&hr, "EmployeeCheckin", uid(&a_out), None).await, "cancel that first");
    assert_eq!(t.list(&alice, "Attendance", json!({})).await.len(), 5, "Alice sees only her own attendance");
    assert_eq!(t.list(&alice, "EmployeeCheckin", json!({})).await.len(), 4, "and her own punches");

    // Cancelling attendance frees its punches for the next run.
    t.k.cancel(&hr, "Attendance", uid(&a1), None).await.expect("cancel attendance");
    assert_eq!(t.get("EmployeeCheckin", uid(&a_out)).await["attendance"], Value::Null);

    let sheet = t.report(&hr, "monthly_attendance_sheet", &[("month", "2026-09-15")]).await.expect("sheet");
    let bob = row(&sheet, "employee_name", "Bob Test");
    assert_eq!((bob["d1"].clone(), bob["d2"].clone(), bob["d5"].clone()), (json!("P"), json!("A"), json!("H")));
    assert_eq!((dec(&bob["present"]), dec(&bob["absent"])), (n("1"), n("4")));
    let own = t.report(&alice, "monthly_attendance_sheet", &[("month", "2026-09-15")]).await.expect("own sheet");
    assert_eq!(own["rows"].as_array().unwrap().len(), 1);
}

// ───────────────────────────── expenses ─────────────────────────────

async fn expense_scenario() {
    let t = T::new("hrexp").await;
    let hr = t.user("hr@hrexp.test", &["HR Manager"]).await;
    let boss = t.user("boss@hrexp.test", &["Employee", "Expense Approver"]).await;
    let other = t.user("other@hrexp.test", &["Expense Approver"]).await;
    let me = t.user("me@hrexp.test", &["Employee"]).await;
    let acct = t.user("acct@hrexp.test", &["Accounts Manager"]).await;
    let m = t.employee("Mira", json!({"user": "boss@hrexp.test"})).await;
    let e = t.employee("Eli", json!({"user": "me@hrexp.test", "reports_to": m["id"]})).await;
    let company = t.get("Company", t.company).await;
    assert!(company["hr_employee_payable_account"].is_string() && company["pay_payroll_payable_account"].is_string(), "HR accounts set up");

    // Travel posts to its own account; food falls back to the company's default expense account.
    let travel_acc = t
        .ins(
            &t.admin,
            "Account",
            json!({"account_name": "Travel Expenses", "company": t.c(), "root_type": "Expense", "parent_account": t.account("Indirect Expenses").await}),
        )
        .await;
    let travel = t.one("ExpenseClaimType", json!({"expense_type": "Travel"})).await;
    t.k.update(&t.admin, "ExpenseClaimType", uid(&travel), obj(json!({"accounts": [{"company": t.c(), "default_account": travel_acc["id"]}]})), None)
        .await
        .unwrap();
    let food = t.one("ExpenseClaimType", json!({"expense_type": "Food"})).await;

    // An advance: requested by the employee, submitted by HR, paid by accounts.
    let adv = t.ins(&me, "EmployeeAdvance", json!({"employee": e["id"], "purpose": "Client visit", "advance_amount": "5000"})).await;
    let adv = t.submit(&hr, "EmployeeAdvance", uid(&adv)).await;
    assert_eq!(adv["status"], json!("Unpaid"));
    assert!(!adv["paid_amount"].is_null() && dec(&adv["paid_amount"]).is_zero(), "nothing paid reads 0, not empty, so the page offers the payment");
    let pay = t.act(&hr, "EmployeeAdvance", uid(&adv), "make_payment_entry", json!({})).await;
    assert_eq!(pay["docstatus"], json!(0), "a draft for accounts");
    assert_eq!(pay["message"], json!("A draft journal entry is made for accounts to post (ERP, Journal Entries)"));
    refused(t.k.submit(&hr, "JournalEntry", vid(&pay), None).await, "not permitted");
    t.submit(&acct, "JournalEntry", vid(&pay)).await;
    let adv = t.get("EmployeeAdvance", uid(&adv)).await;
    assert_eq!((dec(&adv["paid_amount"]), adv["status"].clone()), (n("5000"), json!("Paid")));
    assert_eq!(t.gl("Employee Advances").await, n("5000"));

    // A claim settling the advance, with input tax.
    let claim = t
        .ins(
            &me,
            "ExpenseClaim",
            json!({"employee": e["id"], "posting_date": "2026-10-12",
            "expenses": [{"expense_date": "2026-10-10", "expense_type": travel["id"], "amount": "5000", "description": "Flight"},
                         {"expense_date": "2026-10-11", "expense_type": food["id"], "amount": "1500"}],
            "taxes": [{"account_head": t.account("Input Tax").await, "description": "GST", "rate": "5"}]}),
        )
        .await;
    assert_eq!(
        (dec(&claim["total_sanctioned_amount"]), dec(&claim["grand_total"]), claim["expense_approver"].clone()),
        (n("6500"), n("6825"), json!("boss@hrexp.test"))
    );
    let claim = t.act(&me, "ExpenseClaim", uid(&claim), "get_advances", json!({})).await;
    assert_eq!(dec(&claim["advances"][0]["allocated_amount"]), n("5000"));
    // The approver sanctions less for food; the rate-based tax follows.
    let mut rows = claim["expenses"].as_array().unwrap().clone();
    rows[1]["sanctioned_amount"] = json!("1200");
    let claim = t.k.update(&boss, "ExpenseClaim", vid(&claim), obj(json!({"expenses": rows})), None).await.expect("sanction");
    assert_eq!((dec(&claim["grand_total"]), dec(&claim["outstanding_amount"])), (n("6510"), n("1510")));
    forbidden(t.trans(&other, "ExpenseClaim", uid(&claim), "Approve").await);
    forbidden(t.trans(&me, "ExpenseClaim", uid(&claim), "Approve").await);
    t.trans(&boss, "ExpenseClaim", uid(&claim), "Approve").await.expect("approve claim");
    let claim = t.get("ExpenseClaim", uid(&claim)).await;
    assert_eq!((claim["status"].clone(), dec(&claim["outstanding_amount"])), (json!("Unpaid"), n("1510")));
    assert_eq!(t.gl("Travel Expenses").await, n("5000"));
    assert_eq!(t.gl("Administrative Expenses").await, n("1200"));
    assert_eq!(t.gl("Input Tax").await, n("310"));
    assert_eq!(t.gl("Employee Advances").await, Decimal::ZERO, "advance settled");
    assert_eq!(t.gl("Employee Payables").await, n("-1510"));
    let adv = t.get("EmployeeAdvance", uid(&adv)).await;
    assert_eq!((dec(&adv["claimed_amount"]), adv["status"].clone()), (n("5000"), json!("Claimed")));

    // Paying the claim; it cannot be cancelled while paid.
    refused(t.k.run_action(&hr, "ExpenseClaim", uid(&claim), "make_payment_entry", json!({"amount": "2000"})).await, "between 0 and 1510");
    let reimb = t.act(&hr, "ExpenseClaim", uid(&claim), "make_payment_entry", json!({})).await;
    t.submit(&acct, "JournalEntry", vid(&reimb)).await;
    let claim = t.get("ExpenseClaim", uid(&claim)).await;
    assert_eq!((claim["status"].clone(), dec(&claim["outstanding_amount"])), (json!("Paid"), Decimal::ZERO));
    assert_eq!(t.gl("Employee Payables").await, Decimal::ZERO);
    refused(t.trans(&boss, "ExpenseClaim", uid(&claim), "Cancel").await, "paid");
    t.k.cancel(&acct, "JournalEntry", vid(&reimb), None).await.expect("cancel payment");
    assert_eq!(t.get("ExpenseClaim", uid(&claim)).await["status"], json!("Unpaid"));
    t.trans(&boss, "ExpenseClaim", uid(&claim), "Cancel").await.expect("cancel claim");
    assert_eq!(t.gl("Travel Expenses").await, Decimal::ZERO, "reversed");
    assert_eq!(t.gl("Employee Payables").await, Decimal::ZERO);
    let adv = t.get("EmployeeAdvance", uid(&adv)).await;
    assert_eq!((dec(&adv["claimed_amount"]), dec(&adv["pending_amount"]), adv["status"].clone()), (Decimal::ZERO, n("5000"), json!("Paid")));

    // Returning part of the unused advance.
    let ret = t.act(&hr, "EmployeeAdvance", uid(&adv), "make_return_entry", json!({"amount": "1000"})).await;
    t.submit(&acct, "JournalEntry", vid(&ret)).await;
    let adv = t.get("EmployeeAdvance", uid(&adv)).await;
    assert_eq!((dec(&adv["return_amount"]), dec(&adv["pending_amount"])), (n("1000"), n("4000")));
    assert_eq!(t.gl("Employee Advances").await, n("4000"));
    refused(t.k.cancel(&hr, "EmployeeAdvance", uid(&adv), None).await, "has been paid");

    // A rejected claim posts nothing.
    let small = t
        .ins(&me, "ExpenseClaim", json!({"employee": e["id"], "posting_date": "2026-10-20", "expenses": [{"expense_date": "2026-10-20", "expense_type": food["id"], "amount": "300"}]}))
        .await;
    t.trans(&boss, "ExpenseClaim", uid(&small), "Reject").await.expect("reject");
    assert_eq!(t.get("ExpenseClaim", uid(&small)).await["status"], json!("Rejected"));
    assert_eq!(t.gl("Administrative Expenses").await, Decimal::ZERO);
    refused(
        t.try_ins(
            &me,
            "ExpenseClaim",
            json!({"employee": e["id"], "expenses": [{"expense_date": "2026-10-20", "expense_type": food["id"], "amount": "300", "sanctioned_amount": "400"}]}),
        )
        .await,
        "cannot exceed",
    );
    refused(
        t.try_ins(
            &hr,
            "ExpenseClaim",
            json!({"employee": e["id"], "payable_account": t.account("Primary Bank").await,
        "expenses": [{"expense_date": "2026-10-20", "expense_type": food["id"], "amount": "300"}]}),
        )
        .await,
        "must be a liability account",
    );
    forbidden(
        t.try_ins(&me, "ExpenseClaim", json!({"employee": m["id"], "expenses": [{"expense_date": "2026-10-20", "expense_type": food["id"], "amount": "300"}]}))
            .await,
    );

    let summary = t.report(&hr, "expense_claim_summary", &[("from_date", "2026-04-01"), ("to_date", "2026-10-31")]).await.expect("summary");
    assert_eq!(summary["rows"].as_array().unwrap().len(), 1, "the cancelled claim is left out");
    assert_eq!(summary["rows"][0]["status"], json!("Rejected"));
}

// ───────────────────────────── payroll ─────────────────────────────

async fn payroll_scenario() {
    let t = T::new("hrpay").await;
    let pm = t.user("pm@hrpay.test", &["Payroll Manager"]).await;
    let hr = t.user("hr@hrpay.test", &["HR Manager"]).await;
    let hru = t.user("hruser@hrpay.test", &["HR User"]).await;
    let acct = t.user("acct@hrpay.test", &["Accounts Manager"]).await;
    let p1u = t.user("p1@hrpay.test", &["Employee"]).await;
    let comp = |abbr: &str| {
        let t = &t;
        let abbr = abbr.to_string();
        async move { t.one("SalaryComponent", json!({"abbr": abbr})).await }
    };
    let (bs, hra, sa, pf, it, bonus, le) =
        (comp("BS").await, comp("HRA").await, comp("SA").await, comp("PF").await, comp("IT").await, comp("BON").await, comp("LE").await);
    // Deductions need their own accounts; earnings fall back to Salaries.
    let liability = |name: &str| json!({"account_name": name, "company": t.c(), "root_type": "Liability"});
    let pf_acc = t.ins(&t.admin, "Account", liability("Provident Fund Payable")).await;
    let pt_acc = t.ins(&t.admin, "Account", liability("Professional Tax Payable")).await;
    t.k.update(&pm, "SalaryComponent", uid(&pf), obj(json!({"accounts": [{"company": t.c(), "account": pf_acc["id"]}]})), None).await.unwrap();
    t.k.update(&pm, "SalaryComponent", uid(&it), obj(json!({"accounts": [{"company": t.c(), "account": t.account("Withholding Tax Payable").await}]})), None)
        .await
        .unwrap();
    let pt = t
        .ins(
            &pm,
            "SalaryComponent",
            json!({"component_name": "Professional Tax", "abbr": "PT", "component_type": "Deduction", "amount_based_on_formula": true,
            "formula": "gross > 15000 ? 200 : 0", "depends_on_payment_days": false, "accounts": [{"company": t.c(), "account": pt_acc["id"]}]}),
        )
        .await;
    refused(
        t.try_ins(
            &pm,
            "SalaryComponent",
            json!({"component_name": "Bad", "abbr": "BAD", "component_type": "Earning", "amount_based_on_formula": true, "formula": "BS * 0.1 + FOO"}),
        )
        .await,
        "FOO",
    );
    refused(t.try_ins(&pm, "SalaryComponent", json!({"component_name": "Base", "abbr": "base", "component_type": "Earning"})).await, "reserved");

    let line = |c: &Doc| json!({"salary_component": c["id"]});
    let structure = |earnings: Vec<Value>, deductions: Vec<Value>| {
        json!({"structure_name": "Standard Monthly", "company": t.c(), "payroll_frequency": "Monthly", "earnings": earnings, "deductions": deductions,
               "leave_encashment_amount_per_day": "2000"})
    };
    let mut bad = line(&hra);
    bad["formula"] = json!("BS * 0.4 + XYZ");
    refused(t.try_ins(&pm, "SalaryStructure", structure(vec![line(&bs), bad], vec![])).await, "unknown name XYZ");
    refused(t.try_ins(&pm, "SalaryStructure", structure(vec![line(&hra), line(&bs)], vec![])).await, "unknown name BS");
    let st = t.ins_submit(&pm, "SalaryStructure", structure(vec![line(&bs), line(&hra), line(&sa)], vec![line(&pf), line(&pt), line(&it)])).await;
    assert_eq!(st["earnings"][1]["abbr"], json!("HRA"));

    let slab = t
        .ins(&pm, "IncomeTaxSlab", json!({"slab_name": "New Regime", "effective_from": "2026-04-01", "standard_tax_exemption_amount": "75000",
            "slabs": [{"from_amount": "0", "to_amount": "400000", "percent_deduction": "0"}, {"from_amount": "400000", "to_amount": "800000", "percent_deduction": "5"},
                      {"from_amount": "800000", "to_amount": "1200000", "percent_deduction": "10"}, {"from_amount": "1200000", "to_amount": "0", "percent_deduction": "15"}]}))
        .await;
    let fy = t.ins(&pm, "PayrollPeriod", json!({"period_name": "FY 2026-27", "company": t.c(), "start_date": "2026-04-01", "end_date": "2027-03-31"})).await;
    let p1 = t.employee("Priya", json!({"user": "p1@hrpay.test", "bank_name": "HDFC", "bank_account_no": "0011223344", "ifsc_code": "HDFC0000001"})).await;
    let p2 = t.employee("Rahul", json!({"date_of_joining": "2026-09-16"})).await;
    let p3 = t.employee("Sana", json!({})).await;
    let ssa = |e: &Doc, from: &str, base: &str| json!({"employee": e["id"], "salary_structure": st["id"], "from_date": from, "base": base, "income_tax_slab": slab["id"]});
    let ssa1 = t.ins_submit(&pm, "SalaryStructureAssignment", ssa(&p1, "2026-04-01", "150000")).await;
    refused(t.k.cancel(&pm, "SalaryStructure", uid(&st), None).await, "uses this structure");
    refused(t.try_ins(&pm, "SalaryStructureAssignment", ssa(&p1, "2026-04-01", "160000")).await, "already starts on 2026-04-01");
    let mut no_slab = ssa(&p2, "2026-09-16", "40000");
    no_slab["income_tax_slab"] = Value::Null;
    refused(t.try_ins(&pm, "SalaryStructureAssignment", no_slab).await, "income tax slab");
    t.ins_submit(&pm, "SalaryStructureAssignment", ssa(&p2, "2026-09-16", "40000")).await;
    t.ins_submit(&pm, "SalaryStructureAssignment", ssa(&p3, "2026-04-01", "30000")).await;
    let cat = t.ins(&pm, "EmployeeTaxExemptionCategory", json!({"category_name": "Investments", "max_amount": "150000"})).await;
    t.ins_submit(
        &pm,
        "EmployeeTaxExemptionDeclaration",
        json!({"employee": p1["id"], "payroll_period": fy["id"], "declarations": [{"exemption_category": cat["id"], "amount": "50000"}]}),
    )
    .await;

    // Sana: two days unpaid leave, one absence and a half day; plus a bonus.
    let lwp = t.one("LeaveType", json!({"leave_type_name": "Leave Without Pay"})).await;
    let leave =
        t.ins(&hr, "LeaveApplication", json!({"employee": p3["id"], "leave_type": lwp["id"], "from_date": "2026-09-21", "to_date": "2026-09-22"})).await;
    t.trans(&hr, "LeaveApplication", uid(&leave), "Approve").await.expect("approve lwp");
    t.ins_submit(&hr, "Attendance", json!({"employee": p3["id"], "attendance_date": "2026-09-23", "status": "Absent"})).await;
    t.ins_submit(&hr, "Attendance", json!({"employee": p3["id"], "attendance_date": "2026-09-24", "status": "Half Day"})).await;
    t.ins_submit(&pm, "AdditionalSalary", json!({"employee": p3["id"], "salary_component": bonus["id"], "amount": "5000", "payroll_date": "2026-09-30"})).await;

    // The September run.
    let pe = t.ins(&pm, "PayrollEntry", json!({"company": t.c(), "posting_date": "2026-09-30", "start_date": "2026-09-01", "end_date": "2026-09-30"})).await;
    let pe = t.act(&pm, "PayrollEntry", uid(&pe), "get_employees", json!({})).await;
    assert_eq!(pe["employees"].as_array().unwrap().len(), 3);
    let pe_id = vid(&pe);
    t.submit(&pm, "PayrollEntry", pe_id).await;
    refused(
        t.try_ins(&pm, "PayrollEntry", json!({"company": t.c(), "start_date": "2026-09-01", "end_date": "2026-09-30"})).await,
        "already covers this period",
    );
    t.act(&pm, "PayrollEntry", pe_id, "create_salary_slips", json!({})).await;
    let again = t.act(&pm, "PayrollEntry", pe_id, "create_salary_slips", json!({})).await;
    assert!(again["employees"].as_array().unwrap().iter().all(|r| r["salary_slip"].is_string()));
    let slips = t.list(&pm, "SalarySlip", json!({"payroll_entry": pe_id.to_string()})).await;
    assert_eq!(slips.len(), 3, "creating slips twice makes no duplicates");
    let slip_of = |e: &Doc| {
        let t = &t;
        let e = e["id"].as_str().unwrap().to_string();
        async move {
            let s = t.one("SalarySlip", json!({"employee": e})).await;
            t.get("SalarySlip", uid(&s)).await
        }
    };
    let amount = |s: &Doc, table: &str, abbr: &str| {
        s[table].as_array().unwrap().iter().find(|r| r["abbr"] == json!(abbr)).map(|r| dec(&r["amount"])).unwrap_or_default()
    };
    let s1 = slip_of(&p1).await;
    assert_eq!((dec(&s1["payment_days"]), dec(&s1["gross_pay"])), (n("30"), n("150000")));
    assert_eq!((amount(&s1, "earnings", "BS"), amount(&s1, "earnings", "HRA"), amount(&s1, "earnings", "SA")), (n("75000"), n("30000"), n("45000")));
    assert_eq!((amount(&s1, "deductions", "PF"), amount(&s1, "deductions", "PT")), (n("1800"), n("200")));
    // (148200 × 7 − 75000 − 50000) = 912400 → 20000 + 11240 = 31240 a year, over 7 months.
    assert_eq!(amount(&s1, "deductions", "IT"), n("4462.86"));
    assert_eq!(dec(&s1["net_pay"]), n("143537.14"));
    let s2 = slip_of(&p2).await;
    assert_eq!((dec(&s2["total_working_days"]), dec(&s2["payment_days"])), (n("30"), n("15")), "joined on the 16th");
    assert_eq!((amount(&s2, "earnings", "BS"), dec(&s2["gross_pay"]), amount(&s2, "deductions", "PF")), (n("10000"), n("20000"), n("900")));
    assert_eq!(dec(&s2["net_pay"]), n("18900"));
    let s3 = slip_of(&p3).await;
    assert_eq!((dec(&s3["leave_without_pay"]), dec(&s3["absent_days"]), dec(&s3["payment_days"])), (n("2"), n("1.5"), n("26.5")));
    assert_eq!((amount(&s3, "earnings", "BS"), amount(&s3, "earnings", "BON"), dec(&s3["gross_pay"])), (n("13250"), n("5000"), n("31500")));
    assert_eq!((amount(&s3, "deductions", "PF"), dec(&s3["net_pay"])), (n("1590"), n("29710")));

    refused(t.k.submit(&pm, "SalarySlip", uid(&s1), None).await, "from the payroll entry");
    let pe = t.act(&pm, "PayrollEntry", pe_id, "submit_salary_slips", json!({})).await;
    assert_eq!((pe["status"].clone(), dec(&pe["total_net_pay"]), dec(&pe["total_gross_pay"])), (json!("Slips Submitted"), n("192147.14"), n("201500")));
    let journals = t.scalar_i64("select count(*) from journal_entry where tenant_id = $1 and source_id = $2", pe_id).await;
    assert_eq!(journals, 1, "one accrual for the run");
    assert_eq!(t.gl("Salaries").await, n("201500"));
    assert_eq!(t.gl("Provident Fund Payable").await, n("-4290"));
    assert_eq!(t.gl("Professional Tax Payable").await, n("-600"));
    assert_eq!(t.gl("Withholding Tax Payable").await, n("-4462.86"));
    assert_eq!(t.gl("Payroll Payable").await, n("-192147.14"));
    refused(t.k.cancel(&pm, "SalarySlip", uid(&s1), None).await, "cancel the payroll entry instead");
    refused(t.k.cancel(&pm, "SalaryStructureAssignment", uid(&ssa1), None).await, "computed from this assignment");

    // Employees read their own slips only.
    let own = t.list(&p1u, "SalarySlip", json!({})).await;
    assert_eq!(own.len(), 1);
    assert_eq!(own[0]["employee"], p1["id"]);
    refused(t.k.get(&p1u, "SalarySlip", uid(&s2), false).await, "not found");
    let mine = t.k.get(&p1u, "Employee", uid(&p1), false).await.expect("own employee record");
    assert_eq!(mine["bank_account_no"], json!("0011223344"));
    let masked = t.k.get(&hru, "Employee", uid(&p1), false).await.unwrap();
    assert_eq!(masked["bank_account_no"], json!("•••• 3344"), "HR users see only the last four of bank details");
    assert!(masked.get("bank_name").is_none(), "and nothing of what has no mask");

    // Reports.
    let reg = t.report(&pm, "salary_register", &[("from_date", "2026-09-01"), ("to_date", "2026-09-30")]).await.expect("register");
    assert_eq!(reg["rows"].as_array().unwrap().len(), 3);
    assert_eq!((dec(&reg["totals"]["net_pay"]), dec(&reg["totals"]["c_BS"])), (n("192147.14"), n("98250")));
    let summary = t.report(&pm, "payroll_summary", &[("from_date", "2026-09-01"), ("to_date", "2026-09-30")]).await.expect("summary");
    assert_eq!(dec(&summary["totals"]["gross_pay"]), n("201500"));
    let bank = t.report(&pm, "bank_remittance", &[("payroll_entry", &pe_id.to_string())]).await.expect("remittance");
    assert_eq!(row(&bank, "employee_name", "Priya Test")["bank_account_no"], json!("0011223344"));
    assert_eq!(bank["meta"]["missing_bank_details"], json!(2));
    t.report(&hr, "bank_remittance", &[("payroll_entry", &pe_id.to_string())]).await.expect("HR managers see bank details");
    forbidden(t.report(&hru, "bank_remittance", &[("payroll_entry", &pe_id.to_string())]).await);
    let tax = t.report(&pm, "income_tax_deductions", &[("from_date", "2026-04-01"), ("to_date", "2027-03-31")]).await.expect("tax report");
    assert_eq!(dec(&tax["totals"]["income_tax"]), n("4462.86"));
    // For an AI provider the workspace allowed nothing more, neither: salary slips stay inside the
    // workspace, and bank details are in a field group.
    let provider = pm.for_provider(ferrum_kernel::ctx::Egress::default());
    forbidden(t.report(&provider, "income_tax_deductions", &[("from_date", "2026-04-01"), ("to_date", "2027-03-31")]).await);
    forbidden(t.report(&provider, "bank_remittance", &[("payroll_entry", &pe_id.to_string())]).await);
    let own_reg = t.report(&p1u, "salary_register", &[("from_date", "2026-09-01"), ("to_date", "2026-09-30")]).await.expect("own register");
    assert_eq!(own_reg["rows"].as_array().unwrap().len(), 1);

    // The file the bank pays the run from: refused while anyone paid by bank has no account to pay
    // into, and to those who may not read bank details; then a salary credit transfer to each.
    let file = |params: Value| t.k.run_action(&pm, "PayrollEntry", pe_id, "bank_file", params);
    refused(file(json!({"from_account": "50100012345678"})).await, "no bank account for Rahul Test, Sana Test");
    forbidden(t.k.run_action(&hru, "PayrollEntry", pe_id, "bank_file", json!({})).await);
    t.k.update(&t.admin, "Employee", uid(&p2), obj(json!({"salary_mode": "Cash"})), None).await.expect("Rahul paid in cash");
    t.k.update(&t.admin, "Employee", uid(&p3), obj(json!({"iban": "de89 3704 0044 0532 0130 00"})), None).await.expect("Sana's IBAN");
    refused(file(json!({})).await, "the company's account at the bank");
    refused(file(json!({"format": "MT103", "from_account": "50100012345678"})).await, "format");
    let pain = file(json!({"from_account": "5010 0012 3456 78", "from_bic": "HDFCINBB", "execution_date": "2026-10-01"})).await.expect("pain.001");
    assert_eq!((pain["payments"].clone(), dec(&pain["total"])), (json!(2), n("173247.14")), "Priya and Sana; Rahul in cash");
    assert!(pain["file"]["name"].as_str().unwrap().ends_with("-pain.001.xml"));
    let xml = pain["file"]["content"].as_str().unwrap();
    for part in [
        "<NbOfTxs>2</NbOfTxs><CtrlSum>173247.14</CtrlSum>",
        "<ReqdExctnDt><Dt>2026-10-01</Dt></ReqdExctnDt>",
        "<DbtrAcct><Id><Othr><Id>50100012345678</Id></Othr></Id></DbtrAcct><DbtrAgt><FinInstnId><BICFI>HDFCINBB</BICFI></FinInstnId></DbtrAgt>",
        "<InstdAmt Ccy=\"INR\">143537.14</InstdAmt>",
        "<MmbId>HDFC0000001</MmbId></ClrSysMmbId></FinInstnId></CdtrAgt><Cdtr><Nm>Priya Test</Nm></Cdtr><CdtrAcct><Id><Othr><Id>0011223344</Id></Othr></Id></CdtrAcct>",
        "<InstdAmt Ccy=\"INR\">29710.00</InstdAmt></Amt><Cdtr><Nm>Sana Test</Nm></Cdtr><CdtrAcct><Id><IBAN>DE89370400440532013000</IBAN></Id></CdtrAcct>",
    ] {
        assert!(xml.contains(part), "{part} in {xml}");
    }
    // Asked again a second later (the bank's portal timed out, say), it is the same file under the same message id:
    // a bank given it twice sees one instruction. It is the run's first round, <run>-1, kept on the run; asked for in
    // another format, it is still that file.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let again = file(json!({"from_account": "5010 0012 3456 78", "from_bic": "HDFCINBB", "execution_date": "2026-10-01"})).await.expect("again");
    assert_eq!(again["file"]["content"], pain["file"]["content"], "the same bytes under the same message id");
    let number = t.get("PayrollEntry", pe_id).await["number"].as_str().unwrap().to_string();
    assert!(xml.contains(&format!("<GrpHdr><MsgId>{number}-1</MsgId>")), "message id {number}-1 in {xml}");
    let csv = file(json!({"format": "CSV", "from_account": "50100012345678"})).await.expect("the same file");
    assert_eq!((&csv["file"], &csv["round"]), (&pain["file"], &json!(1)), "round 1's file, whatever is asked");
    // Through the gate the file is given once: the receipt kept for a repeat holds no bank account number.
    let gate = |key: &str| {
        let inv = ferrum_kernel::capability::Invocation::new(
            "payroll_erp.payroll_entry.bank_file",
            json!({"id": pe_id, "params": {"from_account": "5010 0012 3456 78", "from_bic": "HDFCINBB", "execution_date": "2026-10-01"}}),
        );
        t.k.invoke(&pm, inv.key(key))
    };
    let given = gate("bank-1").await.expect("through the gate");
    assert!(!given.repeated && given.result["file"]["content"].is_string(), "the first answer carries the file");
    let repeat = gate("bank-1").await.expect("repeated through the gate");
    assert!(repeat.repeated && repeat.answered_once.is_some(), "a repeat says the file was given once");
    assert!(repeat.result.get("file").is_none(), "and does not carry it: {}", repeat.result);
    let run = t.get("PayrollEntry", pe_id).await;
    let kept: Uuid = run["last_bank_file"].as_str().and_then(|f| f.strip_prefix("/files/")).and_then(|f| f.parse().ok()).expect("a kept file");
    let kept = t.k.read_file(&pm, kept).await.expect("the kept file").2;
    assert_eq!((run["bank_file_rounds"].clone(), kept), (json!(1), xml.as_bytes().to_vec()), "kept on the run as the bank was given it");
    // A new round is asked for on purpose, and pays only whom no earlier round's file pays: nobody, until Rahul is
    // paid by bank. Round 1's file stays as it was.
    refused(file(json!({"new_round": true, "from_account": "50100012345678"})).await, "is in the bank file of an earlier round");
    t.k.update(&t.admin, "Employee", uid(&p2), obj(json!({"salary_mode": "Bank", "bank_account_no": "0099887766", "ifsc_code": "HDFC0000001"})), None)
        .await
        .expect("Rahul paid by bank");
    let second = file(json!({"new_round": true, "from_account": "50100012345678"})).await.expect("round 2");
    let xml2 = second["file"]["content"].as_str().unwrap();
    assert!(xml2.contains(&format!("<GrpHdr><MsgId>{number}-2</MsgId>")) && xml2.contains("<NbOfTxs>1</NbOfTxs>"), "{xml2}");
    assert!(xml2.contains("<Cdtr><Nm>Rahul Test</Nm></Cdtr>") && !xml2.contains("Priya") && !xml2.contains("Sana"), "{xml2}");
    assert_eq!(dec(&pain["total"]) + dec(&second["total"]), n("192147.14"), "the two rounds pay the run once");
    let files: i64 = t.scalar_i64("select count(*) from file_object where tenant_id = $1 and entity = 'PayrollEntry' and record_id = $2", pe_id).await;
    assert_eq!(files, 2, "each round's file is kept");
    assert_eq!(file(json!({})).await.expect("round 2 again")["file"], second["file"]);

    // Paying, then unwinding in order. A bank entry pays what is due, each salary in full.
    refused(t.k.run_action(&pm, "PayrollEntry", pe_id, "make_bank_entry", json!({"amount": "1000"})).await, "pays what is due");
    let bank_entry = t.act(&pm, "PayrollEntry", pe_id, "make_bank_entry", json!({})).await;
    t.submit(&acct, "JournalEntry", vid(&bank_entry)).await;
    let pe = t.get("PayrollEntry", pe_id).await;
    assert_eq!((pe["status"].clone(), dec(&pe["paid_amount"])), (json!("Paid"), n("192147.14")));
    assert_eq!(t.gl("Payroll Payable").await, Decimal::ZERO);
    for sl in &slips {
        let sl = t.get("SalarySlip", uid(sl)).await;
        assert_eq!(dec(&sl["paid_amount"]), dec(&sl["net_pay"]), "each slip paid in full");
    }
    refused(t.k.cancel(&pm, "PayrollEntry", pe_id, None).await, "cancel the bank entry first");
    t.k.cancel(&acct, "JournalEntry", vid(&bank_entry), None).await.expect("cancel bank entry");
    t.k.cancel(&pm, "PayrollEntry", pe_id, None).await.expect("cancel payroll entry");
    assert_eq!(t.gl("Salaries").await, Decimal::ZERO, "accrual reversed");
    assert_eq!(t.gl("Payroll Payable").await, Decimal::ZERO);
    assert_eq!(t.get("SalarySlip", uid(&s1)).await["docstatus"], json!(2));

    // Leave encashment pays unused leave through additional salary.
    let pl = t.one("LeaveType", json!({"leave_type_name": "Privilege Leave"})).await;
    t.ins_submit(
        &hr,
        "LeaveAllocation",
        json!({"employee": p1["id"], "leave_type": pl["id"], "from_date": "2026-01-01", "to_date": "2026-12-31", "new_leaves_allocated": "18"}),
    )
    .await;
    let enc = t
        .ins(&pm, "LeaveEncashment", json!({"employee": p1["id"], "leave_type": pl["id"], "encashment_date": "2026-10-15", "salary_component": le["id"]}))
        .await;
    assert_eq!((dec(&enc["encashable_days"]), dec(&enc["encashment_amount"])), (n("8"), n("16000")), "18 less the 10-day threshold, at 2000 a day");
    let enc = t.submit(&pm, "LeaveEncashment", uid(&enc)).await;
    let extra = t.get("AdditionalSalary", enc["additional_salary"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!((extra["docstatus"].clone(), dec(&extra["amount"])), (json!(1), n("16000")));
    let oct = t.ins(&pm, "SalarySlip", json!({"employee": p1["id"], "start_date": "2026-10-01", "end_date": "2026-10-31"})).await;
    assert_eq!(amount(&oct, "earnings", "LE"), n("16000"));
    t.k.delete(&pm, "SalarySlip", uid(&oct), None).await.unwrap();
    t.k.cancel(&pm, "LeaveEncashment", uid(&enc), None).await.expect("cancel encashment");
    assert_eq!(t.get("AdditionalSalary", uid(&extra)).await["docstatus"], json!(2));

    // The slab's cess and rebate reach the slip. With September's run cancelled, October projects
    // six months of 148,200 taxable, less the 75,000 standard and 50,000 declared exemptions:
    // 764,200, which the slabs tax 18,210, 3,035 a month.
    let october_tax = || async {
        let slip = t.ins(&pm, "SalarySlip", json!({"employee": p1["id"], "start_date": "2026-10-01", "end_date": "2026-10-31"})).await;
        t.k.delete(&pm, "SalarySlip", uid(&slip), None).await.unwrap();
        amount(&slip, "deductions", "IT")
    };
    assert_eq!(october_tax().await, n("3035"));
    let cess = json!({"other_taxes_and_charges": [{"description": "Health and Education Cess", "percent": "4"}]});
    t.k.update(&pm, "IncomeTaxSlab", uid(&slab), obj(cess), None).await.unwrap();
    assert_eq!(october_tax().await, n("3156.40"), "4% on the tax");
    t.k.update(&pm, "IncomeTaxSlab", uid(&slab), obj(json!({"rebate_limit": "1200000", "rebate_max": "60000"})), None).await.unwrap();
    assert_eq!(october_tax().await, Decimal::ZERO, "the rebate takes it all: 764,200 is under 12 lakh");
    t.k.update(&pm, "IncomeTaxSlab", uid(&slab), obj(json!({"rebate_limit": "700000"})), None).await.unwrap();
    assert_eq!(october_tax().await, n("3156.40"), "nor above its limit");
}

// ───────────────────────────── recruitment, lifecycle, appraisal ─────────────────────────────

async fn talent_scenario() {
    let t = T::new("hrtal").await;
    let hr = t.user("hr@hrtal.test", &["HR Manager"]).await;
    let me = t.user("me@hrtal.test", &["Employee"]).await;
    let dept = t.ins(&hr, "Department", json!({"department_name": "Engineering", "company": t.c()})).await;
    let eng = t.ins(&hr, "Designation", json!({"designation_name": "Engineer"})).await;
    let senior = t.ins(&hr, "Designation", json!({"designation_name": "Senior Engineer"})).await;
    let opening = t
        .ins(
            &hr,
            "JobOpening",
            json!({"job_title": "Backend Engineer", "company": t.c(), "designation": eng["id"], "department": dept["id"], "vacancies": 1, "publish": true}),
        )
        .await;
    let applicant = t
        .ins(&hr, "JobApplicant", json!({"applicant_name": "Kiran Rao", "email_id": "kiran@mail.test", "job_opening": opening["id"], "source": "Job Portal"}))
        .await;
    t.ins(&hr, "JobApplicant", json!({"applicant_name": "Lee Park", "email_id": "lee@mail.test", "job_opening": opening["id"], "status": "Rejected"})).await;
    refused(
        t.try_ins(&hr, "JobApplicant", json!({"applicant_name": "Kiran again", "email_id": "kiran@mail.test", "job_opening": opening["id"]})).await,
        "already has this Email Id and Job Opening",
    );
    let interview = |feedback: Value| {
        json!({"job_applicant": applicant["id"], "interview_round": "Technical", "scheduled_on": "2026-10-05T10:00:00+05:30",
        "interviewers": [{"interviewer": "a@hrtal.test"}, {"interviewer": "b@hrtal.test"}], "feedback": feedback})
    };
    refused(t.try_ins(&hr, "Interview", interview(json!([{"interviewer": "z@hrtal.test", "rating": 4, "result": "Cleared"}]))).await, "panel");
    let iv = t
        .ins(
            &hr,
            "Interview",
            interview(
                json!([{"interviewer": "a@hrtal.test", "rating": 4, "result": "Cleared"}, {"interviewer": "b@hrtal.test", "rating": 5, "result": "Cleared"}]),
            ),
        )
        .await;
    assert_eq!((dec(&iv["average_rating"]), iv["status"].clone()), (n("4.5"), json!("Under Review")));
    refused(t.try_ins(&hr, "Interview", interview(json!([{"interviewer": "a@hrtal.test", "rating": 6, "result": "Cleared"}]))).await, "5");

    let offer = t
        .ins_submit(
            &hr,
            "JobOffer",
            json!({"job_applicant": applicant["id"], "company": t.c(), "offer_date": "2026-10-10", "expected_joining_date": "2026-10-20", "ctc": "1800000"}),
        )
        .await;
    assert_eq!((offer["designation"].clone(), offer["status"].clone()), (eng["id"].clone(), json!("Awaiting Response")), "designation from the opening");
    refused(t.k.run_action(&hr, "JobOffer", uid(&offer), "make_employee", json!({})).await, "not available");
    t.act(&hr, "JobOffer", uid(&offer), "accept", json!({})).await;
    assert_eq!(t.get("JobApplicant", uid(&applicant)).await["status"], json!("Accepted"));
    let emp = t.act(&hr, "JobOffer", uid(&offer), "make_employee", json!({"user": "me@hrtal.test"})).await;
    assert_eq!(
        (emp["first_name"].clone(), emp["last_name"].clone(), emp["designation"].clone(), emp["date_of_joining"].clone()),
        (json!("Kiran"), json!("Rao"), eng["id"].clone(), json!("2026-10-20"))
    );
    refused(t.k.run_action(&hr, "JobOffer", uid(&offer), "make_employee", json!({})).await, "already created");
    let op = t.get("JobOpening", uid(&opening)).await;
    assert_eq!((op["hired"].clone(), op["status"].clone()), (json!(1), json!("Closed")));
    refused(t.k.cancel(&hr, "JobOffer", uid(&offer), None).await, "employee was created");
    let pipe = t.report(&hr, "recruitment_pipeline", &[]).await.expect("pipeline");
    let r = row(&pipe, "job_title", "Backend Engineer");
    assert_eq!(
        (r["accepted"].clone(), r["rejected"].clone(), r["interviews"].clone(), r["offers_accepted"].clone(), r["hired"].clone()),
        (json!(1), json!(1), json!(1), json!(1), json!(1))
    );

    // Onboarding checklist.
    let onb = t
        .ins(
            &hr,
            "EmployeeOnboarding",
            json!({"job_applicant": applicant["id"], "employee": emp["id"], "company": t.c(),
            "activities": [{"activity_name": "Laptop", "assignee": "it@hrtal.test"}, {"activity_name": "ID card"}]}),
        )
        .await;
    assert_eq!((onb["status"].clone(), onb["employee_name"].clone()), (json!("Pending"), json!("Kiran Rao")));
    let mut acts = onb["activities"].as_array().unwrap().clone();
    acts[0]["done"] = json!(true);
    let onb = t.k.update(&hr, "EmployeeOnboarding", uid(&onb), obj(json!({"activities": acts.clone()})), None).await.unwrap();
    assert_eq!(onb["status"], json!("In Process"));
    assert!(onb["activities"][0]["completed_on"].is_string());
    acts[1]["done"] = json!(true);
    assert_eq!(t.k.update(&hr, "EmployeeOnboarding", uid(&onb), obj(json!({"activities": acts})), None).await.unwrap()["status"], json!("Completed"));

    // Promotion with history, refused into the future, undone on cancel.
    let eid = vid(&emp);
    refused(
        t.k.submit(
            &hr,
            "EmployeePromotion",
            uid(&t.ins(&hr, "EmployeePromotion", json!({"employee": emp["id"], "promotion_date": "2030-01-01", "new_designation": senior["id"]})).await),
            None,
        )
        .await,
        "before its date",
    );
    refused(
        t.try_ins(&hr, "EmployeePromotion", json!({"employee": emp["id"], "promotion_date": "2026-10-25", "new_designation": eng["id"]})).await,
        "changes nothing",
    );
    let promo = t
        .ins_submit(
            &hr,
            "EmployeePromotion",
            json!({"employee": emp["id"], "promotion_date": "2026-10-25", "new_designation": senior["id"], "revised_ctc": "2100000"}),
        )
        .await;
    assert_eq!(promo["current_designation"], eng["id"], "history kept on the promotion");
    assert_eq!(t.get("Employee", eid).await["designation"], senior["id"]);
    assert_eq!(t.list(&me, "EmployeePromotion", json!({})).await.len(), 2, "the employee sees their promotions");
    let boss = t.employee("Bina", json!({"department": dept["id"]})).await;
    let transfer = t
        .ins_submit(
            &hr,
            "EmployeeTransfer",
            json!({"employee": emp["id"], "transfer_date": "2026-10-26", "new_reports_to": boss["id"], "new_department": dept["id"]}),
        )
        .await;
    assert_eq!(t.get("Employee", eid).await["reports_to"], boss["id"]);
    t.k.cancel(&hr, "EmployeeTransfer", uid(&transfer), None).await.expect("cancel transfer");
    assert_eq!(t.get("Employee", eid).await["reports_to"], Value::Null, "transfer undone");
    let lead = t.ins(&hr, "Designation", json!({"designation_name": "Lead Engineer"})).await;
    let promo2 = t.ins_submit(&hr, "EmployeePromotion", json!({"employee": emp["id"], "promotion_date": "2026-10-27", "new_designation": lead["id"]})).await;
    assert_eq!(promo2["current_designation"], senior["id"]);
    refused(t.k.cancel(&hr, "EmployeePromotion", uid(&promo), None).await, "changed after this promotion");
    t.k.cancel(&hr, "EmployeePromotion", uid(&promo2), None).await.expect("cancel the later promotion");
    t.k.cancel(&hr, "EmployeePromotion", uid(&promo), None).await.expect("cancel promotion");
    assert_eq!(t.get("Employee", eid).await["designation"], eng["id"], "promotion undone");

    // Appraisal: weights must total 100; the employee scores themselves, HR scores and submits.
    refused(
        t.try_ins(
            &hr,
            "AppraisalTemplate",
            json!({"template_title": "Bad", "goals": [{"kra": "A", "per_weightage": "50"}, {"kra": "B", "per_weightage": "40"}]}),
        )
        .await,
        "90%",
    );
    let tpl = t
        .ins(
            &hr,
            "AppraisalTemplate",
            json!({"template_title": "Engineering", "goals": [{"kra": "Delivery", "per_weightage": "60"}, {"kra": "Quality", "per_weightage": "40"}]}),
        )
        .await;
    let cycle = t.ins(&hr, "AppraisalCycle", json!({"cycle_name": "H2 2026", "company": t.c(), "start_date": "2026-10-01", "end_date": "2027-03-31"})).await;
    let started = t.act(&hr, "AppraisalCycle", uid(&cycle), "start", json!({"appraisal_template": tpl["id"]})).await;
    assert_eq!(started["status"], json!("In Progress"));
    let ap = t.one("Appraisal", json!({"employee": emp["id"], "appraisal_cycle": cycle["id"]})).await;
    let ap = t.get("Appraisal", uid(&ap)).await;
    assert_eq!((ap["goals"].as_array().unwrap().len(), ap["stage"].clone()), (2, json!("Self Review")), "goals copied from the template");
    let mut goals = ap["goals"].as_array().unwrap().clone();
    goals[0]["manager_score"] = json!("5");
    refused(t.k.update(&me, "Appraisal", uid(&ap), obj(json!({"goals": goals})), None).await, "not your turn");
    let mut goals = ap["goals"].as_array().unwrap().clone();
    goals[0]["self_score"] = json!("5");
    goals[1]["self_score"] = json!("4");
    let ap = t.k.update(&me, "Appraisal", uid(&ap), obj(json!({"goals": goals})), None).await.expect("self appraisal");
    assert_eq!((dec(&ap["self_score"]), ap["goals"][0]["manager_score"].clone()), (n("4.6"), Value::Null), "employees cannot score for the manager");
    refused(t.k.submit(&hr, "Appraisal", uid(&ap), None).await, "manager's scores come first");
    t.act(&me, "Appraisal", uid(&ap), "submit_self_review", json!({})).await;
    let ap = t.get("Appraisal", uid(&ap)).await;
    let mut goals = ap["goals"].as_array().unwrap().clone();
    goals[0]["manager_score"] = json!("4");
    goals[1]["manager_score"] = json!("3");
    t.k.update(&hr, "Appraisal", uid(&ap), obj(json!({"goals": goals})), None).await.expect("manager scores");
    t.act(&hr, "Appraisal", uid(&ap), "complete_manager_review", json!({})).await;
    let ap = t.submit(&hr, "Appraisal", uid(&ap)).await;
    assert_eq!(dec(&ap["final_score"]), n("3.6"));
    refused(
        t.try_ins(&hr, "Appraisal", json!({"employee": emp["id"], "appraisal_cycle": cycle["id"], "appraisal_template": tpl["id"]})).await,
        "already has appraisal",
    );

    // People reports.
    let dir = t.report(&hr, "employee_directory", &[]).await.expect("directory");
    assert_eq!(dir["totals"]["count"], json!(2));
    let own = t.report(&me, "employee_directory", &[]).await.expect("own directory");
    assert_eq!(own["totals"]["count"], json!(1), "employees only see themselves");
    let hc = t.report(&hr, "headcount", &[("group_by", "Department"), ("from_date", "2026-04-01"), ("to_date", "2026-10-29")]).await.expect("headcount");
    assert_eq!(dec(&hc["totals"]["headcount"]), n("2"));
    let engineering = row(&hc, "group", "Engineering");
    assert_eq!((engineering["headcount"].clone(), engineering["joined"].clone()), (json!(2), json!(1)));
    t.k.update(&hr, "Employee", uid(&boss), obj(json!({"date_of_birth": "1990-11-05"})), None).await.unwrap();
    let ev = t.report(&hr, "employee_events", &[("from_date", "2026-10-29"), ("days", "30")]).await.expect("events");
    let b = row(&ev, "event", "Birthday");
    assert_eq!((b["date"].clone(), b["years"].clone()), (json!("2026-11-05"), json!(36)));
    // Run for an AI provider the workspace allowed nothing more: a birthday is a date of birth.
    let provider = hr.for_provider(ferrum_kernel::ctx::Egress::default());
    let ev = t.report(&provider, "employee_events", &[("from_date", "2026-10-29"), ("days", "30")]).await.expect("events for a provider");
    assert!(ev["rows"].as_array().unwrap().iter().all(|r| r["event"] != json!("Birthday")), "{ev}");

    // ───────────── training ─────────────
    let asha = t.employee("Training Asha", json!({})).await;
    let ravi = t.employee("Training Ravi", json!({})).await;
    let program = t.ins(&t.admin, "TrainingProgram", json!({"program_name": "Fire safety", "company": t.c(), "valid_for_months": 12, "mandatory": true})).await;
    let session = t
        .ins(
            &t.admin,
            "TrainingEvent",
            json!({"title": "Fire safety, March", "program": program["id"], "company": t.c(), "held_on": "2026-03-31",
                   "attendees": [{"employee": asha["id"], "result": "Passed"}, {"employee": ravi["id"]}]}),
        )
        .await;
    assert!(t.k.submit(&t.admin, "TrainingEvent", uid(&session), None).await.is_err(), "everyone has to be marked first");
    let marks = json!({"attendees": [{"employee": asha["id"], "result": "Passed"}, {"employee": ravi["id"], "result": "Failed"}]});
    t.k.update(&t.admin, "TrainingEvent", uid(&session), marks.as_object().cloned().unwrap(), None).await.expect("marked");
    t.submit(&t.admin, "TrainingEvent", uid(&session)).await;
    let records = t.list(&t.admin, "TrainingRecord", json!({"program": program["id"]})).await;
    assert_eq!(records.len(), 1, "who passed: {records:?}");
    assert_eq!((records[0]["employee"].clone(), records[0]["valid_until"].as_str()), (asha["id"].clone(), Some("2027-03-31")));
    t.k.cancel(&t.admin, "TrainingEvent", uid(&session), None).await.expect("cancelled");
    assert!(t.list(&t.admin, "TrainingRecord", json!({"program": program["id"]})).await.is_empty(), "cancelling it takes it off");
}

/// Hire to retire (FERRUM-JOURNEY-003): hired from an accepted offer with a sign-in, onboarded,
/// then separated. Submitting the separation makes them one who leaves on its relieving date;
/// until that day their sign-in works, on it HR's upkeep ends it (Ferrum deprovisions the user,
/// their work moving to their manager), once. Their full and final statement then gathers their
/// open claim and unsettled advance, takes gratuity and a recovery added by hand, and one journal
/// entry settles all of it and pays the difference.
async fn retire_scenario() {
    let t = T::new("hrret").await;
    let hr = t.user("hr@hrret.test", &["HR Manager"]).await;
    let acct = t.user("acct@hrret.test", &["Accounts Manager"]).await;
    // What the actions read, their pages ask for: a parameter left undeclared can never be given
    // from a page (Allocate Leaves could not work from one, needing its dates).
    let asks = |entity: &str, action: &str| -> Vec<String> {
        let ent = hr.schema.entity(entity).unwrap();
        ent.def.actions.iter().find(|a| a.name == action).unwrap().params.iter().map(|p| p.name.clone()).collect()
    };
    for (entity, action, names) in [
        ("JobOffer", "make_employee", &["date_of_joining", "user"][..]),
        // declare-lists (queue/hr.md, 20 Nov): "declare every list and row parameter BEFORE the platform starts refusing
        // undeclared ones": the employees and weekdays lists these handlers read are declared beside the others.
        ("LeavePolicy", "assign_allocations", &["from_date", "to_date", "company", "carry_forward", "employees"]),
        ("LeavePolicy", "accrue", &["on"]),
        ("HolidayList", "add_weekly_offs", &["weekday", "weekdays"]),
        ("ShiftType", "mark_attendance", &["up_to"]),
        ("ExpenseClaim", "make_payment_entry", &["amount", "bank_account", "posting_date", "submit"]),
        ("EmployeeAdvance", "make_payment_entry", &["amount", "bank_account", "posting_date", "submit"]),
        ("EmployeeAdvance", "make_return_entry", &["amount", "bank_account", "posting_date", "submit"]),
        ("FullAndFinalStatement", "make_payment_entry", &["bank_account", "posting_date", "submit"]),
    ] {
        assert_eq!(asks(entity, action), names, "{entity}.{action}");
    }
    t.user("mona@hrret.test", &["Employee"]).await;
    t.user("kiran@hrret.test", &["Employee"]).await;
    let mona = t.employee("Mona", json!({"user": "mona@hrret.test"})).await;
    let eng = t.ins(&hr, "Designation", json!({"designation_name": "Engineer"})).await;
    let opening = t.ins(&hr, "JobOpening", json!({"job_title": "Engineer", "company": t.c(), "designation": eng["id"], "vacancies": 1})).await;
    let applicant = t.ins(&hr, "JobApplicant", json!({"applicant_name": "Kiran Rao", "email_id": "kiran@mail.test", "job_opening": opening["id"]})).await;
    let offer = t
        .ins_submit(
            &hr,
            "JobOffer",
            json!({"job_applicant": applicant["id"], "company": t.c(), "offer_date": "2026-01-10", "expected_joining_date": "2026-02-01"}),
        )
        .await;
    t.act(&hr, "JobOffer", uid(&offer), "accept", json!({})).await;
    let emp = t.act(&hr, "JobOffer", uid(&offer), "make_employee", json!({"user": "kiran@hrret.test"})).await;
    let kiran = vid(&emp);
    assert_eq!(emp["entity"], json!("Employee"), "the page opens the new employee");
    assert!(emp["message"].as_str().unwrap().ends_with(": Kiran Rao joins on 2026-02-01"), "{}", emp["message"]);
    t.k.update(&hr, "Employee", kiran, obj(json!({"reports_to": mona["id"]})), None).await.expect("reports to Mona");
    let onboarding = t
        .ins(&hr, "EmployeeOnboarding", json!({"employee": kiran.to_string(), "company": t.c(), "activities": [{"activity_name": "Laptop", "done": true}]}))
        .await;
    assert_eq!(onboarding["status"], json!("Completed"));
    // While employed: a claim approved and not yet paid, and an advance paid and not yet settled.
    let travel = t.one("ExpenseClaimType", json!({"expense_type": "Travel"})).await;
    let claim = t
        .ins(
            &hr,
            "ExpenseClaim",
            json!({"employee": kiran.to_string(), "expenses": [{"expense_date": "2026-03-02", "expense_type": travel["id"], "amount": "1200"}]}),
        )
        .await;
    t.trans(&hr, "ExpenseClaim", uid(&claim), "Approve").await.expect("claim approved");
    let adv = t.ins_submit(&hr, "EmployeeAdvance", json!({"employee": kiran.to_string(), "purpose": "Conference", "advance_amount": "2000"})).await;
    let paid = t.act(&hr, "EmployeeAdvance", uid(&adv), "make_payment_entry", json!({})).await;
    t.submit(&acct, "JournalEntry", vid(&paid)).await;
    let signed_in = t.k.login("hrret", "kiran@hrret.test", PW).await.expect("Kiran signs in");
    let active = |email: &'static str| {
        let t = &t;
        async move {
            let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
            sqlx::query_scalar::<_, bool>("select is_active from app_user where tenant_id = $1 and email = $2::citext")
                .bind(t.tenant)
                .bind(email)
                .fetch_one(&mut *tx)
                .await
                .unwrap()
        }
    };
    let today: chrono::NaiveDate = chrono::Utc::now().date_naive();

    // ───────────── a separation needs its day; submitted, the employee leaves on it ─────────────
    let undated = t.ins(&hr, "EmployeeSeparation", json!({"employee": kiran.to_string(), "reason": "Resignation"})).await;
    refused(t.k.submit(&hr, "EmployeeSeparation", uid(&undated), None).await, "relieving_date");
    let later = today + chrono::Duration::days(10);
    let leaving = t
        .ins_submit(
            &hr,
            "EmployeeSeparation",
            json!({"employee": kiran.to_string(), "reason": "Resignation", "relieving_date": later.to_string(), "exit_interview": "Moving cities"}),
        )
        .await;
    let e = t.get("Employee", kiran).await;
    assert_eq!((e["status"].clone(), e["relieving_date"].clone()), (json!("Active"), json!(later.to_string())), "at work until their last working day");
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.expect("upkeep");
    assert!(active("kiran@hrret.test").await, "their sign-in works until the day");

    // Cancelled, they stay; separated again on a day already past, they are Left at once and the
    // upkeep ends the sign-in, once.
    t.k.cancel(&hr, "EmployeeSeparation", uid(&leaving), None).await.expect("cancelled");
    let e = t.get("Employee", kiran).await;
    assert_eq!((e["status"].clone(), e["relieving_date"].clone()), (json!("Active"), Value::Null));
    let yesterday = today - chrono::Duration::days(1);
    let left = t
        .ins_submit(
            &hr,
            "EmployeeSeparation",
            json!({"employee": kiran.to_string(), "reason": "Resignation", "resignation_letter_date": yesterday.to_string(), "relieving_date": yesterday.to_string()}),
        )
        .await;
    assert_eq!(t.get("Employee", kiran).await["status"], json!("Left"), "the last working day has passed");
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.expect("upkeep");
    assert!(!active("kiran@hrret.test").await, "deprovisioned once the last working day has passed");
    assert!(active("mona@hrret.test").await, "nobody else");
    assert!(t.k.login("hrret", "kiran@hrret.test", PW).await.is_err(), "no sign-in after leaving");
    assert!(t.k.load_ctx(t.tenant, signed_in.user, Some(signed_in.token_version), "it".into()).await.is_err(), "their session ended");
    let audits = |action: &'static str| {
        let t = &t;
        async move {
            let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
            sqlx::query_scalar::<_, i64>("select count(*) from audit_event where tenant_id = $1 and entity = 'User' and action = $2")
                .bind(t.tenant)
                .bind(action)
                .fetch_one(&mut *tx)
                .await
                .unwrap()
        }
    };
    let ended = audits("deprovision").await;
    assert_eq!(ended, 1, "recorded once");
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.expect("upkeep again");
    assert_eq!(audits("deprovision").await, ended, "an inactive user is not touched again");

    // ───────────── the full and final statement: gathered, added to, settled at once ─────────────
    refused(t.k.run_action(&hr, "EmployeeSeparation", uid(&leaving), "make_full_and_final", json!({})).await, "not available");
    refused(t.try_ins(&hr, "FullAndFinalStatement", json!({"employee": kiran.to_string(), "separation": leaving["id"]})).await, "is not submitted");
    refused(t.try_ins(&hr, "FullAndFinalStatement", json!({"employee": mona["id"], "separation": left["id"]})).await, "another employee's");
    let made = t.act(&hr, "EmployeeSeparation", uid(&left), "make_full_and_final", json!({})).await;
    assert_eq!((made["entity"].clone(), made["message"].clone()), (json!("FullAndFinalStatement"), json!("The statement is made with the 2 amounts open")));
    let sid = vid(&made);
    let again = t.act(&hr, "EmployeeSeparation", uid(&left), "make_full_and_final", json!({})).await;
    assert_eq!(vid(&again), sid, "one statement per separation");
    refused(t.try_ins(&hr, "FullAndFinalStatement", json!({"employee": kiran.to_string(), "separation": left["id"]})).await, "already has its statement");
    let st = t.get("FullAndFinalStatement", sid).await;
    let (claim_line, advance_line) = (&st["payables"][0], &st["receivables"][0]);
    assert_eq!((claim_line["reference_type"].clone(), dec(&claim_line["amount"])), (json!("Expense Claim"), n("1200")));
    assert_eq!((advance_line["reference_type"].clone(), dec(&advance_line["amount"])), (json!("Employee Advance"), n("2000")));
    assert_eq!((dec(&st["net_payable"]), st["status"].clone()), (n("-800"), json!("Draft")));
    // Gratuity paid and notice not served recovered, added by hand; gathering again keeps them.
    let mut payables = st["payables"].as_array().unwrap().clone();
    payables.push(json!({"component": "Gratuity", "account": t.account("Salaries").await, "amount": "15000"}));
    let mut receivables = st["receivables"].as_array().unwrap().clone();
    receivables.push(json!({"component": "Notice not served", "account": t.account("Other Income").await, "amount": "500"}));
    t.k.update(&hr, "FullAndFinalStatement", sid, obj(json!({"payables": payables, "receivables": receivables})), None).await.expect("lines added");
    let st = t.act(&hr, "FullAndFinalStatement", sid, "get_outstanding", json!({})).await;
    assert_eq!((st["payables"].as_array().unwrap().len(), st["receivables"].as_array().unwrap().len()), (2, 2));
    assert_eq!((dec(&st["total_payable"]), dec(&st["total_receivable"]), dec(&st["net_payable"])), (n("16200"), n("2500"), n("13700")));
    let st = t.submit(&hr, "FullAndFinalStatement", sid).await;
    assert_eq!(st["status"], json!("Unpaid"));

    // One entry: what is paid debited, what is recovered credited, the difference from the bank.
    // Changed so it no longer says what the statement says, it is refused.
    let bank = t.gl("Primary Bank").await;
    let je = t.act(&hr, "FullAndFinalStatement", sid, "make_payment_entry", json!({})).await;
    let salaries = t.account("Salaries").await;
    let mut lines = je["accounts"].as_array().unwrap().clone();
    for l in lines.iter_mut() {
        if l["account"] == json!(salaries) {
            l["debit"] = json!("14000");
        } else if dec(&l["credit"]) == n("13700") {
            l["credit"] = json!("12700");
        }
    }
    refused(t.k.update(&acct, "JournalEntry", vid(&je), obj(json!({"accounts": lines})), None).await, "must debit what");
    t.submit(&acct, "JournalEntry", vid(&je)).await;
    let st = t.get("FullAndFinalStatement", sid).await;
    assert_eq!((st["status"].clone(), st["journal_entry"].clone()), (json!("Paid"), je["id"].clone()));
    let c = t.get("ExpenseClaim", uid(&claim)).await;
    assert_eq!((c["status"].clone(), dec(&c["outstanding_amount"])), (json!("Paid"), Decimal::ZERO));
    let a = t.get("EmployeeAdvance", uid(&adv)).await;
    assert_eq!((a["status"].clone(), dec(&a["pending_amount"])), (json!("Returned"), Decimal::ZERO));
    assert_eq!((t.gl("Employee Payables").await, t.gl("Employee Advances").await), (Decimal::ZERO, Decimal::ZERO));
    assert_eq!((t.gl("Salaries").await, t.gl("Other Income").await, t.gl("Primary Bank").await), (n("15000"), n("-500"), bank - n("13700")));
    refused(t.k.run_action(&hr, "FullAndFinalStatement", sid, "make_payment_entry", json!({})).await, "not available");
    refused(t.k.cancel(&hr, "FullAndFinalStatement", sid, None).await, "cancel its journal entry first");

    // The entry cancelled, everything is open again; the statement cancelled, the separation can
    // have a new one.
    t.k.cancel(&acct, "JournalEntry", vid(&je), None).await.expect("entry cancelled");
    let st = t.get("FullAndFinalStatement", sid).await;
    assert_eq!((st["status"].clone(), st["journal_entry"].clone()), (json!("Unpaid"), Value::Null));
    assert_eq!(dec(&t.get("ExpenseClaim", uid(&claim)).await["outstanding_amount"]), n("1200"));
    assert_eq!(dec(&t.get("EmployeeAdvance", uid(&adv)).await["pending_amount"]), n("2000"));
    t.k.cancel(&hr, "FullAndFinalStatement", sid, None).await.expect("statement cancelled");
    assert_eq!(t.get("FullAndFinalStatement", sid).await["status"], json!("Cancelled"));
    let anew = t.act(&hr, "EmployeeSeparation", uid(&left), "make_full_and_final", json!({})).await;
    assert_ne!(vid(&anew), sid, "a new statement once the old one is cancelled");
}

// ───────────────────────────── employer contributions ─────────────────────────────

/// The employer's share of provident fund (its wage ceiling written in the formula, on the pay
/// earned) and of insurance (prorated by payment days): computed like any component, never part of
/// gross or net pay, on the slip and in the register in a section of their own, posted with the run
/// (the cost by the employee's cost centre, against what is owed) and reversed with it.
async fn contribution_scenario() {
    let t = T::new("hrcon").await;
    let pm = t.user("pm@hrcon.test", &["Payroll Manager"]).await;
    let account = |name: &str, root: &str| json!({"account_name": name, "company": t.c(), "root_type": root});
    let pf_owed = t.ins(&t.admin, "Account", account("Employer PF Payable", "Liability")).await;
    let ins_owed = t.ins(&t.admin, "Account", account("Insurance Payable", "Liability")).await;
    let pf_cost = t.ins(&t.admin, "Account", account("Employer PF Cost", "Expense")).await;
    let ops = t.ins(&t.admin, "CostCenter", json!({"cost_center_name": "Operations", "company": t.c()})).await;
    let comp = |abbr: &str| {
        let t = &t;
        let abbr = abbr.to_string();
        async move { t.one("SalaryComponent", json!({"abbr": abbr})).await }
    };
    let (bs, hra, sa) = (comp("BS").await, comp("HRA").await, comp("SA").await);
    let epf = t
        .ins(
            &pm,
            "SalaryComponent",
            json!({"component_name": "Employer Provident Fund", "abbr": "EPF", "component_type": "Employer Contribution", "amount_based_on_formula": true,
                   "formula": "min(BS * payment_days / working_days, 15000) * 0.12", "depends_on_payment_days": false,
                   "accounts": [{"company": t.c(), "account": pf_owed["id"], "expense_account": pf_cost["id"]}]}),
        )
        .await;
    let eins = t
        .ins(
            &pm,
            "SalaryComponent",
            json!({"component_name": "Employer Insurance", "abbr": "EINS", "component_type": "Employer Contribution", "amount_based_on_formula": true,
                   "formula": "gross * 0.0325", "depends_on_payment_days": true}),
        )
        .await;
    let line = |c: &Doc| json!({"salary_component": c["id"]});
    let structure = |earnings: Vec<Value>, contributions: Vec<Value>| json!({"structure_name": "With Contributions", "company": t.c(), "payroll_frequency": "Monthly", "earnings": earnings, "employer_contributions": contributions});
    refused(t.try_ins(&pm, "SalaryStructure", structure(vec![line(&bs), line(&epf)], vec![])).await, "Employer Provident Fund is not an earning");
    refused(t.try_ins(&pm, "SalaryStructure", structure(vec![line(&bs)], vec![line(&hra)])).await, "House Rent Allowance is not an employer contribution");
    let st = t.ins_submit(&pm, "SalaryStructure", structure(vec![line(&bs), line(&hra), line(&sa)], vec![line(&epf), line(&eins)])).await;
    let priya = t.employee("Priya", json!({"payroll_cost_center": ops["id"]})).await;
    let rahul = t.employee("Rahul", json!({"date_of_joining": "2026-09-16"})).await;
    for (e, from, base) in [(&priya, "2026-04-01", "150000"), (&rahul, "2026-09-16", "40000")] {
        t.ins_submit(&pm, "SalaryStructureAssignment", json!({"employee": e["id"], "salary_structure": st["id"], "from_date": from, "base": base})).await;
    }

    let pe = t.ins(&pm, "PayrollEntry", json!({"company": t.c(), "posting_date": "2026-09-30", "start_date": "2026-09-01", "end_date": "2026-09-30"})).await;
    let pe_id = vid(&t.act(&pm, "PayrollEntry", uid(&pe), "get_employees", json!({})).await);
    t.submit(&pm, "PayrollEntry", pe_id).await;
    t.act(&pm, "PayrollEntry", pe_id, "create_salary_slips", json!({})).await;
    let slip_of = |e: &Doc| {
        let t = &t;
        let e = e["id"].as_str().unwrap().to_string();
        async move {
            let s = t.one("SalarySlip", json!({"employee": e})).await;
            t.get("SalarySlip", uid(&s)).await
        }
    };
    let amount = |s: &Doc, table: &str, abbr: &str| {
        s[table].as_array().unwrap().iter().find(|r| r["abbr"] == json!(abbr)).map(|r| dec(&r["amount"])).unwrap_or_default()
    };
    // Priya: 12% of the 15,000 ceiling, not of her 75,000 basic; 3.25% of her gross.
    let s1 = slip_of(&priya).await;
    assert_eq!((amount(&s1, "employer_contributions", "EPF"), amount(&s1, "employer_contributions", "EINS")), (n("1800"), n("4875")));
    assert_eq!(
        (dec(&s1["gross_pay"]), dec(&s1["net_pay"]), dec(&s1["total_employer_contribution"])),
        (n("150000"), n("150000"), n("6675")),
        "never in gross or net pay"
    );
    assert!(s1["earnings"].as_array().unwrap().iter().chain(s1["deductions"].as_array().unwrap()).all(|r| r["abbr"] != json!("EPF")));
    // Rahul joined on the 16th: 12% of the 10,000 basic he earned, and half a month's insurance.
    let s2 = slip_of(&rahul).await;
    assert_eq!((amount(&s2, "employer_contributions", "EPF"), amount(&s2, "employer_contributions", "EINS")), (n("1200"), n("650")));
    assert_eq!((dec(&s2["gross_pay"]), dec(&s2["net_pay"]), dec(&s2["total_employer_contribution"])), (n("20000"), n("20000"), n("1850")));

    // Every contribution needs the account it is owed on.
    refused(t.k.run_action(&pm, "PayrollEntry", pe_id, "submit_salary_slips", json!({})).await, "set the account of salary component Employer Insurance");
    t.k.update(&pm, "SalaryComponent", uid(&eins), obj(json!({"accounts": [{"company": t.c(), "account": ins_owed["id"]}]})), None).await.unwrap();
    t.act(&pm, "PayrollEntry", pe_id, "submit_salary_slips", json!({})).await;
    // The cost debited (its own expense account, else Salaries), what is owed credited.
    assert_eq!((t.gl("Employer PF Cost").await, t.gl("Employer PF Payable").await), (n("3000"), n("-3000")));
    assert_eq!((t.gl("Insurance Payable").await, t.gl("Salaries").await), (n("-5525"), n("175525")), "170,000 of pay and 5,525 of insurance");
    assert_eq!(t.gl("Payroll Payable").await, n("-170000"), "net pay is what is paid, as before");
    let on_ops: Decimal = {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        sqlx::query_scalar(
            "select coalesce(sum(l.debit), 0) from journal_line l join e_account a on a.tenant_id = l.tenant_id and a.id = l.account_id \
             where l.tenant_id = $1 and a.account_name = 'Employer PF Cost' and l.cost_center_id = $2",
        )
        .bind(t.tenant)
        .bind(uid(&ops))
        .fetch_one(&mut *tx)
        .await
        .unwrap()
    };
    assert_eq!(on_ops, n("1800"), "Priya's share on her cost centre");

    // The register shows them in their own columns, after the deductions.
    let reg = t.report(&pm, "salary_register", &[("from_date", "2026-09-01"), ("to_date", "2026-09-30")]).await.expect("register");
    assert_eq!((dec(&reg["totals"]["c_EPF"]), dec(&reg["totals"]["c_EINS"]), dec(&reg["totals"]["gross_pay"])), (n("3000"), n("5525"), n("170000")));
    let keys: Vec<&str> = reg["columns"].as_array().unwrap().iter().map(|c| c["key"].as_str().or(c["name"].as_str()).unwrap_or_default()).collect();
    let at = |k: &str| keys.iter().position(|c| *c == k).unwrap_or_else(|| panic!("{k} in {keys:?}"));
    assert!(at("c_SA") < at("c_EINS") && at("c_EPF") < at("gross_pay"), "{keys:?}");

    // Cancelled, the run takes its contributions back with it.
    t.k.cancel(&pm, "PayrollEntry", pe_id, None).await.expect("cancel run");
    for a in ["Employer PF Cost", "Employer PF Payable", "Insurance Payable", "Salaries", "Payroll Payable"] {
        assert_eq!(t.gl(a).await, Decimal::ZERO, "{a}");
    }
}

// ───────────────────────────── opening figures, a leaver's tax ─────────────────────────────

/// Opening year-to-date figures for a company moving here mid-year, and for a joiner with a
/// previous employer's income: income tax counts them, they never count twice, and the year's tax
/// is the same as if the whole year had been made here. A leaver's last slip settles the year.
async fn opening_scenario() {
    let t = T::with("hropen", &["payroll"]).await;
    let pm = t.user("pm@hropen.test", &["Payroll Manager"]).await;
    let it = t.one("SalaryComponent", json!({"abbr": "IT"})).await;
    let bonus = t.one("SalaryComponent", json!({"abbr": "BON"})).await;
    let pay = t
        .ins(
            &pm,
            "SalaryComponent",
            json!({"component_name": "Pay", "abbr": "PAY", "component_type": "Earning", "amount_based_on_formula": true, "formula": "base", "depends_on_payment_days": true}),
        )
        .await;
    let st = t
        .ins_submit(
            &pm,
            "SalaryStructure",
            json!({"structure_name": "Monthly", "company": t.c(), "payroll_frequency": "Monthly", "earnings": [{"salary_component": pay["id"]}],
                   "deductions": [{"salary_component": it["id"]}]}),
        )
        .await;
    let slab = t
        .ins(&pm, "IncomeTaxSlab", json!({"slab_name": "New Regime", "effective_from": "2026-04-01", "standard_tax_exemption_amount": "75000",
            "slabs": [{"from_amount": "0", "to_amount": "400000", "percent_deduction": "0"}, {"from_amount": "400000", "to_amount": "800000", "percent_deduction": "5"},
                      {"from_amount": "800000", "to_amount": "1200000", "percent_deduction": "10"}, {"from_amount": "1200000", "to_amount": "0", "percent_deduction": "15"}]}))
        .await;
    let fy = t.ins(&pm, "PayrollPeriod", json!({"period_name": "FY 2026-27", "company": t.c(), "start_date": "2026-04-01", "end_date": "2027-03-31"})).await;
    let hire = |first: &'static str, joined: &'static str| {
        let (t, pm, st, slab) = (&t, &pm, &st, &slab);
        async move {
            let e = t.employee(first, json!({"date_of_joining": joined})).await;
            let from = if joined > "2026-04-01" { joined } else { "2026-04-01" };
            t.ins_submit(
                pm,
                "SalaryStructureAssignment",
                json!({"employee": e["id"], "salary_structure": st["id"], "from_date": from, "base": "100000", "income_tax_slab": slab["id"]}),
            )
            .await;
            e
        }
    };
    let months: Vec<(String, String)> = (0..12)
        .map(|i| {
            let first = chrono::NaiveDate::from_ymd_opt(2026, 4, 1).unwrap().checked_add_months(chrono::Months::new(i)).unwrap();
            let last = first.checked_add_months(chrono::Months::new(1)).unwrap() - chrono::Duration::days(1);
            (first.to_string(), last.to_string())
        })
        .collect();
    let slip = |e: &Doc, m: usize| {
        let (t, pm, e, (from, to)) = (&t, &pm, e["id"].clone(), months[m].clone());
        async move { t.ins_submit(pm, "SalarySlip", json!({"employee": e, "start_date": from, "end_date": to})).await }
    };
    let tax = |s: &Doc| s["deductions"].as_array().unwrap().iter().find(|r| r["abbr"] == json!("IT")).map(|r| dec(&r["amount"])).unwrap_or_default();

    // Asha's whole year is made here, with a bonus in November.
    let asha = hire("Asha", "2024-06-01").await;
    t.ins_submit(&pm, "AdditionalSalary", json!({"employee": asha["id"], "salary_component": bonus["id"], "amount": "300000", "payroll_date": "2026-11-20"}))
        .await;
    let mut hers = Vec::new();
    for m in 0..12 {
        hers.push(slip(&asha, m).await);
    }
    let (to_december, tax_to_december): (Decimal, Decimal) =
        hers[..9].iter().map(|s| (dec(&s["taxable_earnings"]), tax(s))).fold((Decimal::ZERO, Decimal::ZERO), |a, b| (a.0 + b.0, a.1 + b.1));

    // Ben's company moved here in January: his April to December comes as opening figures,
    // imported like other records. They may not reach into months already paid here.
    let ben = hire("Ben", "2024-06-01").await;
    let opening = |e: &Doc, up_to: &str| json!({"employee": e["id"], "payroll_period": fy["id"], "up_to_date": up_to, "taxable_earnings": money(to_december), "tax_deducted": money(tax_to_december)});
    refused(t.try_ins(&pm, "PayrollOpening", opening(&asha, "2026-12-31")).await, "already pays Asha Test here");
    refused(t.try_ins(&pm, "PayrollOpening", opening(&ben, "2027-04-30")).await, "is outside payroll period FY 2026-27");
    let (made, failed) = t.k.import_rows(&pm, "PayrollOpening", &[opening(&ben, "2026-12-31")]).await.expect("import");
    assert!(failed.is_empty(), "{failed:?}");
    t.submit(&pm, "PayrollOpening", made[0].as_str().unwrap().parse().unwrap()).await;
    refused(t.try_ins(&pm, "PayrollOpening", opening(&ben, "2026-11-30")).await, "already cover this payroll period");
    refused(
        t.try_ins(&pm, "SalarySlip", json!({"employee": ben["id"], "start_date": "2026-12-01", "end_date": "2026-12-31"})).await,
        "already count Ben Test's pay up to 2026-12-31",
    );
    // January to March here: each month's tax, and so the year's, agrees to the cent with Asha's.
    let mut year_ben = tax_to_december;
    for m in 9..12 {
        let s = slip(&ben, m).await;
        assert_eq!(tax(&s), tax(&hers[m]), "{}", months[m].0);
        year_ben += tax(&s);
    }
    let year_asha: Decimal = hers.iter().map(tax).sum();
    assert_eq!(year_ben, year_asha);
    assert!(year_asha > Decimal::ZERO);

    // Chen joins in October from an employer who paid him 600,000 and deducted 25,000 since April:
    // taxed on the year's 1,125,000 (after the standard 75,000) with credit for what was paid,
    // 52,500 less 25,000 over the six months left, not on his pay here alone.
    let chen = hire("Chen", "2026-10-01").await;
    let alone = t.ins(&pm, "SalarySlip", json!({"employee": chen["id"], "start_date": "2026-10-01", "end_date": "2026-10-31"})).await;
    assert_eq!(tax(&alone), n("1041.67"), "without what came before, 525,000 a year");
    t.k.delete(&pm, "SalarySlip", uid(&alone), None).await.unwrap();
    t.ins_submit(
        &pm,
        "PayrollOpening",
        json!({"employee": chen["id"], "payroll_period": fy["id"], "up_to_date": "2026-09-30", "previous_employer": "Old Co",
               "previous_employer_income": "600000", "previous_employer_tax": "25000"}),
    )
    .await;
    assert_eq!(tax(&slip(&chen, 6).await), n("4583.33"));

    // The year's income tax report counts the opening figures, on columns of their own: Ben's year
    // agrees to the cent with Asha's, made entirely here, and Chen's shows both employers.
    let year = t.report(&pm, "income_tax_deductions", &[("from_date", "2026-04-01"), ("to_date", "2027-03-31")]).await.expect("tax report");
    let (a, b, c) = (row(&year, "employee_name", "Asha Test"), row(&year, "employee_name", "Ben Test"), row(&year, "employee_name", "Chen Test"));
    let year_taxable: Decimal = hers.iter().map(|s| dec(&s["taxable_earnings"])).sum();
    assert_eq!((dec(&a["total_taxable"]), dec(&a["total_tax"]), a["slips"].clone()), (year_taxable, year_asha, json!(12)));
    assert_eq!((dec(&b["opening_taxable"]), dec(&b["opening_tax"]), b["slips"].clone()), (to_december, tax_to_december, json!(3)));
    assert_eq!((dec(&b["total_taxable"]), dec(&b["total_tax"])), (year_taxable, year_asha), "the same year, to the cent");
    assert_eq!((dec(&c["previous_employer_income"]), dec(&c["previous_employer_tax"])), (n("600000"), n("25000")));
    assert_eq!((dec(&c["taxable_earnings"]), dec(&c["income_tax"])), (n("100000"), n("4583.33")));
    assert_eq!((dec(&c["total_taxable"]), dec(&c["total_tax"])), (n("700000"), n("29583.33")), "both employers");
    assert_eq!(dec(&year["totals"]["total_tax"]), dec(&a["total_tax"]) + dec(&b["total_tax"]) + dec(&c["total_tax"]));

    // Dia leaves on 15 August, paid a bonus of 800,000 with her last pay: her last slip taxes the
    // year she actually had (400,000 to July, 48,387.10 and the bonus in August, less 75,000:
    // 57,338.71) less the 17,500 deducted, instead of spreading it over months she will not work.
    let dia = hire("Dia", "2024-06-01").await;
    for m in 0..4 {
        assert_eq!(tax(&slip(&dia, m).await), n("4375"));
    }
    t.ins_submit(&pm, "AdditionalSalary", json!({"employee": dia["id"], "salary_component": bonus["id"], "amount": "800000", "payroll_date": "2026-08-10"}))
        .await;
    t.ins_submit(
        &t.admin,
        "EmployeeSeparation",
        json!({"employee": dia["id"], "reason": "Resignation", "resignation_letter_date": "2026-07-16", "relieving_date": "2026-08-15"}),
    )
    .await;
    let last = slip(&dia, 4).await;
    assert_eq!((dec(&last["payment_days"]), last["final_settlement"].clone()), (n("15"), json!(true)));
    assert_eq!(tax(&last), n("39838.71"));
}

// ───────────────────────────── notice, leaving and the full and final statement ─────────────────────────────

/// Notice served in full, short, waived and ended early by the employer; leave taken while serving
/// it; a separation withdrawn; a death; gratuity either side of the minimum service; the statement
/// gathering it all, adjusted with a reason, posted and paid; and a workspace upgraded from when a
/// separation made its employee Left at once.
async fn notice_scenario() {
    let t = T::new("hrnotice").await;
    let hr = t.user("hr@hrnotice.test", &["HR Manager"]).await;
    let pm = t.user("pm@hrnotice.test", &["Payroll Manager"]).await;
    let acct = t.user("acct@hrnotice.test", &["Accounts Manager"]).await;
    // India's gratuity: 15 days' basic a year on a 26-day month, after five years.
    let rule = json!({"hr_notice_period_days": 30, "hr_gratuity_min_years": 5, "hr_gratuity_days_per_year": "15", "hr_gratuity_days_in_month": "26",
                      "hr_gratuity_pay_formula": "BS"});
    t.k.update(&t.admin, "Company", t.company, obj(rule), None).await.expect("the company's rules");
    let comp = |abbr: &str| {
        let t = &t;
        let abbr = abbr.to_string();
        async move { t.one("SalaryComponent", json!({"abbr": abbr})).await }
    };
    let (bs, hra, sa) = (comp("BS").await, comp("HRA").await, comp("SA").await);
    let st = t
        .ins_submit(
            &pm,
            "SalaryStructure",
            json!({"structure_name": "Simple", "company": t.c(), "payroll_frequency": "Monthly",
                   "earnings": [{"salary_component": bs["id"]}, {"salary_component": hra["id"]}, {"salary_component": sa["id"]}]}),
        )
        .await;
    let pl = t.one("LeaveType", json!({"leave_type_name": "Privilege Leave"})).await;
    let hire = |first: &'static str, extra: Value| {
        let (t, hr, pm, st, pl) = (&t, &hr, &pm, &st, &pl);
        async move {
            let e = t.employee(first, extra).await;
            t.ins_submit(
                pm,
                "SalaryStructureAssignment",
                json!({"employee": e["id"], "salary_structure": st["id"], "from_date": "2026-04-01", "base": "62000"}),
            )
            .await;
            t.ins_submit(
                hr,
                "LeaveAllocation",
                json!({"employee": e["id"], "leave_type": pl["id"], "from_date": "2026-01-01", "to_date": "2026-12-31", "new_leaves_allocated": "18"}),
            )
            .await;
            e
        }
    };
    let separate = |e: &Doc, reason: &str, given: &str, last: &str, extra: Value| {
        let mut v = obj(json!({"employee": e["id"], "reason": reason, "resignation_letter_date": given, "relieving_date": last}));
        v.extend(obj(extra));
        let t = &t;
        let hr = &hr;
        async move { t.ins_submit(hr, "EmployeeSeparation", Value::Object(v)).await }
    };
    let statement = |sep: &Doc| {
        let (t, hr, sep) = (&t, &hr, uid(sep));
        async move { t.get("FullAndFinalStatement", vid(&t.act(hr, "EmployeeSeparation", sep, "make_full_and_final", json!({})).await)).await }
    };
    let lines = |st: &Doc, table: &str| -> Vec<(String, Decimal)> {
        st[table].as_array().unwrap().iter().map(|r| (r["reference_type"].as_str().unwrap_or("").to_string(), dec(&r["amount"]))).collect()
    };
    let notice = |sep: &Doc| {
        (sep["notice_period_days"].clone(), sep["notice_served_days"].clone(), sep["notice_shortfall_days"].clone(), sep["shortfall_settlement"].clone())
    };

    // ───────────── served in full; withdrawn ─────────────
    let sam = hire("Sam", json!({})).await;
    let sep = separate(&sam, "Resignation", "2026-07-01", "2026-07-31", json!({})).await;
    assert_eq!(notice(&sep), (json!(30), json!(30), json!(0), Value::Null), "the company's 30 days, served");
    assert_eq!(t.get("Employee", uid(&sam)).await["status"], json!("Left"), "the last working day has passed");
    t.k.cancel(&hr, "EmployeeSeparation", uid(&sep), None).await.expect("withdrawn");
    let e = t.get("Employee", uid(&sam)).await;
    assert_eq!((e["status"].clone(), e["relieving_date"].clone()), (json!("Active"), Value::Null), "everything as it was");
    refused(
        t.try_ins(&hr, "EmployeeSeparation", json!({"employee": sam["id"], "resignation_letter_date": "2026-08-02", "relieving_date": "2026-08-01"})).await,
        "after the last working day",
    );

    // ───────────── served short, leave taken while serving it: the statement ─────────────
    // Nina owes 60 days' notice, resigns on 11 July and leaves on 20 August (40 days), having taken
    // two days of privilege leave on the 10th and 11th.
    let nina = hire("Nina", json!({"notice_period_days": 60})).await;
    let leave =
        t.ins(&hr, "LeaveApplication", json!({"employee": nina["id"], "leave_type": pl["id"], "from_date": "2026-08-10", "to_date": "2026-08-11"})).await;
    t.trans(&hr, "LeaveApplication", uid(&leave), "Approve").await.expect("leave approved");
    let sep = separate(&nina, "Resignation", "2026-07-11", "2026-08-20", json!({})).await;
    assert_eq!(notice(&sep), (json!(60), json!(40), json!(20), json!("Recover from Employee")));
    let fnf = statement(&sep).await;
    // A day's pay is August's 62,000 over its 31 days: 2,000.
    assert_eq!(lines(&fnf, "payables"), vec![("Salary Slip".to_string(), n("40000")), ("Leave Encashment".to_string(), n("32000"))], "{fnf:?}");
    assert_eq!(lines(&fnf, "receivables"), vec![("Notice Recovery".to_string(), n("40000"))]);
    assert_eq!(dec(&fnf["payables"][1]["quantity"]), n("16"), "18 less the two taken during notice");
    assert_eq!(dec(&fnf["net_payable"]), n("32000"));
    let slip = t.get("SalarySlip", fnf["payables"][0]["reference"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!(
        (slip["start_date"].clone(), slip["end_date"].clone(), dec(&slip["payment_days"]), slip["docstatus"].clone()),
        (json!("2026-08-01"), json!("2026-08-31"), n("20"), json!(0))
    );
    // Adjusted, with a reason; the last pay follows its slip.
    let fid = uid(&fnf);
    let mut recv = fnf["receivables"].as_array().unwrap().clone();
    recv[0]["amount"] = json!("30000");
    refused(
        t.k.update(&hr, "FullAndFinalStatement", fid, obj(json!({"receivables": recv.clone()})), None).await,
        "say why Notice not served differs from the 40000 gathered",
    );
    recv[0]["reason"] = json!("Five days bought out by the new employer");
    let mut pays = fnf["payables"].as_array().unwrap().clone();
    pays[0]["amount"] = json!("41000");
    pays[0]["reason"] = json!("rounding");
    refused(t.k.update(&hr, "FullAndFinalStatement", fid, obj(json!({"payables": pays})), None).await, "is its salary slip's net pay");
    t.k.update(&hr, "FullAndFinalStatement", fid, obj(json!({"receivables": recv})), None).await.expect("adjusted");
    let fnf = t.act(&hr, "FullAndFinalStatement", fid, "get_outstanding", json!({})).await;
    assert_eq!(lines(&obj(fnf.clone()), "receivables"), vec![("Notice Recovery".to_string(), n("30000"))], "gathering again keeps the adjustment");
    assert_eq!(fnf["receivables"][0]["reason"], json!("Five days bought out by the new employer"));
    let slip_id: Uuid = fnf["payables"][0]["reference"].as_str().unwrap().parse().unwrap();
    assert_eq!(t.list(&t.admin, "SalarySlip", json!({"employee": nina["id"]})).await.len(), 1, "made again, not twice");

    // Submitted: the slip with it (its accrual posted), the leave used up; then paid.
    t.submit(&hr, "FullAndFinalStatement", fid).await;
    assert_eq!(t.get("SalarySlip", slip_id).await["docstatus"], json!(1));
    assert_eq!((t.gl("Salaries").await, t.gl("Payroll Payable").await), (n("40000"), n("-40000")));
    let balance = |e: &Doc| {
        let (t, e, pl) = (&t, e["id"].clone(), pl["id"].clone());
        async move { t.list(&t.admin, "LeaveLedgerEntry", json!({"employee": e, "leave_type": pl})).await.iter().map(|l| dec(&l["leaves"])).sum::<Decimal>() }
    };
    assert_eq!(balance(&nina).await, Decimal::ZERO, "18 allocated, 2 taken, 16 encashed");
    let bank = t.gl("Primary Bank").await;
    let je = t.act(&hr, "FullAndFinalStatement", fid, "make_payment_entry", json!({})).await;
    t.submit(&acct, "JournalEntry", vid(&je)).await;
    assert_eq!(t.gl("Payroll Payable").await, Decimal::ZERO, "the last pay paid");
    assert_eq!((t.gl("Salaries").await, t.gl("Primary Bank").await), (n("42000"), bank - n("42000")), "40,000 + 32,000 − 30,000");
    refused(t.k.cancel(&hr, "EmployeeSeparation", uid(&sep), None).await, "settles this separation; cancel it first");
    // Unwound in order: the slip cancelled with the statement, the leave given back.
    t.k.cancel(&acct, "JournalEntry", vid(&je), None).await.expect("entry cancelled");
    t.k.cancel(&hr, "FullAndFinalStatement", fid, None).await.expect("statement cancelled");
    assert_eq!(t.get("SalarySlip", slip_id).await["docstatus"], json!(2));
    assert_eq!((t.gl("Salaries").await, t.gl("Payroll Payable").await), (Decimal::ZERO, Decimal::ZERO));
    assert_eq!(balance(&nina).await, n("16"));

    // ───────────── waived; ended early by the employer ─────────────
    let omar = hire("Omar", json!({})).await;
    let sep = separate(&omar, "Resignation", "2026-07-21", "2026-08-10", json!({"shortfall_settlement": "Waive"})).await;
    assert_eq!(notice(&sep), (json!(30), json!(20), json!(10), json!("Waive")));
    let fnf = statement(&sep).await;
    assert!(lines(&fnf, "receivables").is_empty() && lines(&fnf, "payables").iter().all(|l| l.0 != "Notice Pay"), "waived: neither way");
    let tara = hire("Tara", json!({})).await;
    let sep = separate(&tara, "Termination", "2026-08-01", "2026-08-11", json!({})).await;
    assert_eq!(notice(&sep), (json!(30), json!(10), json!(20), json!("Pay in Lieu of Notice")));
    let fnf = statement(&sep).await;
    assert!(lines(&fnf, "payables").contains(&("Notice Pay".to_string(), n("40000"))), "{:?}", lines(&fnf, "payables"));

    // ───────────── gratuity either side of five years; a death ─────────────
    let gratuity = |st: &Doc| lines(st, "payables").into_iter().find(|l| l.0 == "Gratuity").map(|l| l.1);
    let uma = hire("Uma", json!({"date_of_joining": "2021-08-21"})).await;
    let fnf = statement(&separate(&uma, "Resignation", "2026-07-20", "2026-08-19", json!({})).await).await;
    assert_eq!(gratuity(&fnf), None, "a day short of five years");
    let vik = hire("Vik", json!({"date_of_joining": "2021-08-10"})).await;
    let fnf = statement(&separate(&vik, "Resignation", "2026-07-20", "2026-08-19", json!({})).await).await;
    assert_eq!(gratuity(&fnf), Some(n("89423.08")), "31,000 × 15 / 26 × 5");
    let dev = hire("Dev", json!({"date_of_joining": "2023-01-01", "notice_period_days": 60})).await;
    let sep = separate(&dev, "Death", "2026-08-14", "2026-08-14", json!({})).await;
    assert_eq!(notice(&sep), (json!(0), json!(0), json!(0), Value::Null), "no notice is due");
    let fnf = statement(&sep).await;
    assert_eq!(gratuity(&fnf), Some(n("71538.46")), "the minimum waived; three years and seven months count as four");

    // ───────────── serving notice now ─────────────
    let today = chrono::Utc::now().date_naive();
    let day = |n: i64| (today + chrono::Duration::days(n)).to_string();
    t.user("ria@hrnotice.test", &["Employee"]).await;
    let casual = t.one("LeaveType", json!({"leave_type_name": "Casual Leave"})).await;
    let policy = t
        .ins(&hr, "LeavePolicy", json!({"title": "Monthly", "year_starts": "January", "leave_policy_details": [{"leave_type": casual["id"], "annual_allocation": "12", "accrual": "Monthly"}]}))
        .await;
    let ria = t.employee("Ria", json!({"user": "ria@hrnotice.test", "leave_policy": policy["id"]})).await;
    let sep = separate(&ria, "Resignation", &day(-10), &day(20), json!({})).await;
    let e = t.get("Employee", uid(&ria)).await;
    assert_eq!((e["status"].clone(), e["relieving_date"].clone()), (json!("Active"), json!(day(20))), "at work until the last working day");
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.expect("upkeep");
    assert_eq!(t.get("Employee", uid(&ria)).await["status"], json!("Active"));
    let accrued = t.list(&t.admin, "LeaveAllocation", json!({"employee": ria["id"], "leave_policy": policy["id"]})).await;
    assert_eq!(accrued.len(), 1, "still accruing leave: the upkeep granted her this year's shares");
    let dir = call(&t, Some(&hr), "GET", "directory", &[], Value::Null).await.expect("directory");
    let her = dir["people"].as_array().unwrap().iter().find(|p| p["id"] == ria["id"]).expect("still in the directory");
    assert_eq!(her["leaving"], json!(day(20)), "shown as serving notice");
    // Time passes: the day after the last working day, the upkeep makes her Left and ends her sign-in.
    {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        for table in ["e_employee", "e_employee_separation"] {
            let (key, id) = if table == "e_employee" { ("id", uid(&ria)) } else { ("id", uid(&sep)) };
            sqlx::query(sqlx::AssertSqlSafe(format!("update {table} set relieving_date = $3::date where tenant_id = $1 and {key} = $2")))
                .bind(t.tenant)
                .bind(id)
                .bind(day(-1))
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
    }
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.expect("upkeep");
    assert_eq!(t.get("Employee", uid(&ria)).await["status"], json!("Left"));
    assert!(t.k.login("hrnotice", "ria@hrnotice.test", PW).await.is_err(), "her sign-in ended");
    assert!(call(&t, Some(&hr), "GET", "directory", &[], Value::Null).await.unwrap()["people"].as_array().unwrap().iter().all(|p| p["id"] != ria["id"]));

    // ───────────── upgrading: those the old release made Left while serving notice ─────────────
    let old = t.employee("Olu", json!({})).await;
    separate(&old, "Resignation", &day(-5), &day(25), json!({})).await;
    let gone = t.employee("Gil", json!({})).await;
    separate(&gone, "Resignation", &day(-40), &day(-10), json!({})).await;
    {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        sqlx::query("update e_employee set status = 'Left' where tenant_id = $1 and id = $2").bind(t.tenant).bind(uid(&old)).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    let hr_package = ferrum_app_hr::packages().unwrap().into_iter().find(|p| p.manifest.package == "hr").unwrap();
    let fill = hr_package.manifest.backfills.iter().find(|b| b.name == "serving_notice").expect("the backfill");
    {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        let sql = format!("update e_employee t set {} where t.tenant_id = $1 and ({})", fill.set, fill.needs);
        let changed = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(t.tenant).execute(&mut *tx).await.unwrap().rows_affected();
        tx.commit().await.unwrap();
        assert_eq!(changed, 1, "Olu only");
    }
    assert_eq!((t.get("Employee", uid(&old)).await["status"].clone(), t.get("Employee", uid(&gone)).await["status"].clone()), (json!("Active"), json!("Left")));
}

// ───────────────────────────── corrections, off-cycle pay, held salaries ─────────────────────────────

/// One employee's slip corrected after the run was paid, up and down, and before it was paid; an
/// off-cycle bonus between two regular runs; a salary held through the next run and through a full
/// and final statement; a whole run with a corrected slip cancelled. The payroll payable account
/// agrees with what is owed at every step, and the bank file with the bank entry.
async fn corrections_scenario() {
    let t = T::new("hrfix").await;
    let pm = t.user("pm@hrfix.test", &["Payroll Manager"]).await;
    let hr = t.user("hr@hrfix.test", &["HR Manager"]).await;
    let acct = t.user("acct@hrfix.test", &["Accounts Manager"]).await;
    let comp = |abbr: &str| {
        let t = &t;
        let abbr = abbr.to_string();
        async move { t.one("SalaryComponent", json!({"abbr": abbr})).await }
    };
    let (bs, hra, sa, pf, it, bonus) = (comp("BS").await, comp("HRA").await, comp("SA").await, comp("PF").await, comp("IT").await, comp("BON").await);
    let account = |name: &str, root: &str| json!({"account_name": name, "company": t.c(), "root_type": root});
    let pf_acc = t.ins(&t.admin, "Account", account("Provident Fund Payable", "Liability")).await;
    let epf_owed = t.ins(&t.admin, "Account", account("Employer PF Payable", "Liability")).await;
    let epf_cost = t.ins(&t.admin, "Account", account("Employer PF Cost", "Expense")).await;
    let ops = t.ins(&t.admin, "CostCenter", json!({"cost_center_name": "Operations", "company": t.c()})).await;
    t.k.update(&pm, "SalaryComponent", uid(&pf), obj(json!({"accounts": [{"company": t.c(), "account": pf_acc["id"]}]})), None).await.unwrap();
    t.k.update(&pm, "SalaryComponent", uid(&it), obj(json!({"accounts": [{"company": t.c(), "account": t.account("Withholding Tax Payable").await}]})), None)
        .await
        .unwrap();
    let epf = t
        .ins(
            &pm,
            "SalaryComponent",
            json!({"component_name": "Employer Provident Fund", "abbr": "EPF", "component_type": "Employer Contribution", "amount_based_on_formula": true,
                   "formula": "min(BS * payment_days / working_days, 15000) * 0.12", "depends_on_payment_days": false,
                   "accounts": [{"company": t.c(), "account": epf_owed["id"], "expense_account": epf_cost["id"]}]}),
        )
        .await;
    let line = |c: &Doc| json!({"salary_component": c["id"]});
    let st = t
        .ins_submit(
            &pm,
            "SalaryStructure",
            json!({"structure_name": "Standard", "company": t.c(), "payroll_frequency": "Monthly", "earnings": [line(&bs), line(&hra), line(&sa)],
                   "deductions": [line(&pf), line(&it)], "employer_contributions": [line(&epf)]}),
        )
        .await;
    let slab = t
        .ins(&pm, "IncomeTaxSlab", json!({"slab_name": "New Regime", "effective_from": "2026-04-01", "standard_tax_exemption_amount": "75000",
            "slabs": [{"from_amount": "0", "to_amount": "400000", "percent_deduction": "0"}, {"from_amount": "400000", "to_amount": "800000", "percent_deduction": "5"},
                      {"from_amount": "800000", "to_amount": "1200000", "percent_deduction": "10"}, {"from_amount": "1200000", "to_amount": "0", "percent_deduction": "15"}]}))
        .await;
    t.ins(&pm, "PayrollPeriod", json!({"period_name": "FY 2026-27", "company": t.c(), "start_date": "2026-04-01", "end_date": "2027-03-31"})).await;
    let hire = |first: &'static str, base: &'static str, extra: Value| {
        let (t, pm, st, slab) = (&t, &pm, &st, &slab);
        async move {
            let mut v = obj(json!({"bank_name": "HDFC", "bank_account_no": format!("00{}", first.len() * 1111), "ifsc_code": "HDFC0000001"}));
            v.extend(obj(extra));
            let e = t.employee(first, Value::Object(v)).await;
            t.ins_submit(
                pm,
                "SalaryStructureAssignment",
                json!({"employee": e["id"], "salary_structure": st["id"], "from_date": "2026-04-01", "base": base, "income_tax_slab": slab["id"]}),
            )
            .await;
            e
        }
    };
    let asha = hire("Asha", "150000", json!({"payroll_cost_center": ops["id"]})).await;
    let ben = hire("Ben", "100000", json!({})).await;
    let chen = hire("Chen", "80000", json!({})).await;
    // Dev earns what Ben does and is paid September's bonus with September, not after it.
    let dev = hire("Dev", "100000", json!({})).await;
    let extra = |e: &Doc, amount: &str, day: &str, off_cycle: bool| {
        let (t, pm) = (&t, &pm);
        let v = json!({"employee": e["id"], "salary_component": bonus["id"], "amount": amount, "payroll_date": day, "off_cycle": off_cycle,
                       "deduct_full_tax": false});
        async move { t.ins_submit(pm, "AdditionalSalary", v).await }
    };
    extra(&dev, "5000", "2026-09-30", false).await;

    let make_run = |start: &str, end: &str, off_cycle: bool| {
        let (t, pm) = (&t, &pm);
        let v = json!({"company": t.c(), "posting_date": end, "start_date": start, "end_date": end, "off_cycle": off_cycle});
        async move {
            let pe = t.ins(pm, "PayrollEntry", v).await;
            let pe = t.act(pm, "PayrollEntry", uid(&pe), "get_employees", json!({})).await;
            let id = vid(&pe);
            t.submit(pm, "PayrollEntry", id).await;
            t.act(pm, "PayrollEntry", id, "create_salary_slips", json!({})).await;
            id
        }
    };
    let submit_slips = |pe: Uuid| {
        let (t, pm) = (&t, &pm);
        async move { t.act(pm, "PayrollEntry", pe, "submit_salary_slips", json!({})).await }
    };
    let slip_of = |e: &Doc, start: &str| {
        let t = &t;
        let f = json!({"employee": e["id"], "start_date": start, "docstatus": 1, "off_cycle": false});
        async move { t.get("SalarySlip", uid(&t.one("SalarySlip", f).await)).await }
    };
    let amount = |s: &Doc, table: &str, abbr: &str| {
        s[table].as_array().unwrap().iter().find(|r| r["abbr"] == json!(abbr)).map(|r| dec(&r["amount"])).unwrap_or_default()
    };
    let net = |s: &Doc| dec(&s["net_pay"]);
    // The bank file's transfers by name, and its total; then the bank entry, posted.
    let file = |pe: Uuid| {
        let (t, pm) = (&t, &pm);
        async move {
            let f = t.act(pm, "PayrollEntry", pe, "bank_file", json!({"format": "CSV", "from_account": "50100012345678"})).await;
            let rows: HashMap<String, Decimal> = f["file"]["content"]
                .as_str()
                .unwrap()
                .lines()
                .skip(1)
                .map(|l| {
                    let c: Vec<&str> = l.split(',').collect();
                    (c[0].to_string(), n(c[5]))
                })
                .collect();
            (rows, dec(&f["total"]))
        }
    };
    let pay = |pe: Uuid| {
        let (t, pm, acct) = (&t, &pm, &acct);
        async move {
            let je = t.act(pm, "PayrollEntry", pe, "make_bank_entry", json!({})).await;
            let je = t.submit(acct, "JournalEntry", vid(&je)).await;
            je["accounts"].as_array().unwrap().iter().map(|l| dec(&l["debit"])).sum::<Decimal>()
        }
    };
    let payable = || t.gl("Payroll Payable");
    // What every live run slip still owes, which the payroll payable account holds.
    let owed = || async {
        let slips = t.list(&t.admin, "SalarySlip", json!({"docstatus": 1})).await;
        slips.iter().map(|s| dec(&s["net_pay"]) - dec(&s["paid_amount"])).sum::<Decimal>()
    };

    // ───────────── September, paid by bank ─────────────
    let sep = make_run("2026-09-01", "2026-09-30", false).await;
    submit_slips(sep).await;
    let (rows, total) = file(sep).await;
    assert_eq!(rows.len(), 4);
    assert_eq!(pay(sep).await, total, "the bank file pays what the bank entry pays");
    assert_eq!(payable().await, Decimal::ZERO);
    let (salaries, epf_paid) = (t.gl("Salaries").await, t.gl("Employer PF Payable").await);
    let (s_asha, s_ben, s_chen) = (slip_of(&asha, "2026-09-01").await, slip_of(&ben, "2026-09-01").await, slip_of(&chen, "2026-09-01").await);
    assert_eq!(dec(&s_ben["paid_amount"]), net(&s_ben));

    // ───────────── Ben's slip corrected upward after it was paid ─────────────
    refused(t.k.cancel(&pm, "SalarySlip", uid(&s_ben), None).await, "correct it (Correct)");
    let fix = t.act(&pm, "SalarySlip", uid(&s_ben), "make_correction", json!({})).await;
    assert_eq!(t.get("SalarySlip", uid(&s_ben)).await["docstatus"], json!(2));
    assert_eq!(payable().await, net(&s_ben), "his share taken back: what the bank paid him is owed back until the correction posts");
    extra(&ben, "5000", "2026-09-30", false).await;
    let fixed = t.submit(&pm, "SalarySlip", vid(&fix)).await;
    assert_eq!((fixed["replaces"].clone(), t.get("SalarySlip", uid(&s_ben)).await["replaced_by"].clone()), (s_ben["id"].clone(), fixed["id"].clone()));
    assert_eq!((amount(&fixed, "earnings", "BON"), dec(&fixed["paid_amount"])), (n("5000"), net(&s_ben)));
    let owed_ben = net(&fixed) - net(&s_ben);
    assert!(owed_ben > Decimal::ZERO && owed_ben < n("5000"), "the bonus less its tax: {owed_ben}");
    assert_eq!(payable().await, -owed_ben, "still owed to him");
    assert_eq!(t.gl("Salaries").await, salaries + n("5000"));
    // As if the bonus had been paid with September: Dev's slip is the same.
    let s_dev = slip_of(&dev, "2026-09-01").await;
    for f in ["gross_pay", "taxable_earnings", "income_tax_deducted", "net_pay"] {
        assert_eq!(dec(&fixed[f]), dec(&s_dev[f]), "{f}");
    }
    // Nobody else is touched; the run's row for Ben is the correction.
    assert_eq!(
        (t.get("SalarySlip", uid(&s_asha)).await["version"].clone(), net(&t.get("SalarySlip", uid(&s_asha)).await)),
        (s_asha["version"].clone(), net(&s_asha))
    );
    let run = t.get("PayrollEntry", sep).await;
    let row_ben = run["employees"].as_array().unwrap().iter().find(|r| r["employee"] == ben["id"]).unwrap().clone();
    assert_eq!((row_ben["salary_slip"].clone(), run["status"].clone()), (fixed["id"].clone(), json!("Slips Submitted")));

    // ───────────── Chen's corrected downward: a day absent ─────────────
    // His September is paid: the day waits for its correction (0.11.0).
    t.act(&pm, "SalarySlip", uid(&s_chen), "choose_late_changes", json!({"handling": "Correct the Slip"})).await;
    t.ins_submit(&hr, "Attendance", json!({"employee": chen["id"], "attendance_date": "2026-09-15", "status": "Absent"})).await;
    let fix = t.act(&pm, "SalarySlip", uid(&s_chen), "make_correction", json!({})).await;
    let fixed_c = t.submit(&pm, "SalarySlip", vid(&fix)).await;
    let excess = net(&s_chen) - net(&fixed_c);
    assert!(excess > Decimal::ZERO);
    assert_eq!((dec(&fixed_c["payment_days"]), dec(&fixed_c["paid_amount"])), (n("29"), net(&s_chen)));
    assert_eq!(payable().await, excess - owed_ben, "Chen owes his excess back; Ben is owed his difference");
    assert_eq!(payable().await, -owed().await);
    assert_eq!(t.gl("Employer PF Payable").await, epf_paid, "his employer's share is under its ceiling either way");

    // ───────────── October: Chen's excess taken from his pay, Ben's owed paid with it ─────────────
    let oct = make_run("2026-10-01", "2026-10-31", false).await;
    submit_slips(oct).await;
    let o_chen = slip_of(&chen, "2026-10-01").await;
    assert_eq!((dec(&o_chen["recovery_amount"]), dec(&o_chen["recovery_left"])), (excess, Decimal::ZERO));
    assert_eq!(dec(&o_chen["gross_pay"]) - dec(&o_chen["total_deduction"]), net(&o_chen), "shown as a deduction from his pay");
    assert_eq!(dec(&t.get("SalarySlip", uid(&fixed_c)).await["paid_amount"]), net(&fixed_c), "his corrected September is settled");
    // A correction before the run is paid: Asha's October, with a bonus she was due.
    let o_asha = slip_of(&asha, "2026-10-01").await;
    let fix = t.act(&pm, "SalarySlip", uid(&o_asha), "make_correction", json!({})).await;
    extra(&asha, "10000", "2026-10-31", false).await;
    let o_asha = t.submit(&pm, "SalarySlip", vid(&fix)).await;
    assert_eq!((amount(&o_asha, "earnings", "BON"), dec(&o_asha["paid_amount"])), (n("10000"), Decimal::ZERO));
    assert_eq!(payable().await, -owed().await);
    let (rows, total) = file(oct).await;
    let o_ben = slip_of(&ben, "2026-10-01").await;
    assert_eq!(rows["Ben Test"], net(&o_ben) + owed_ben, "his October and what September still owed him");
    assert_eq!((rows["Chen Test"], rows["Asha Test"]), (net(&o_chen), net(&o_asha)));
    assert_eq!(pay(oct).await, total);
    assert_eq!(payable().await, Decimal::ZERO);
    for pe in [sep, oct] {
        assert_eq!(t.get("PayrollEntry", pe).await["status"], json!("Paid"));
    }
    refused(t.k.run_action(&pm, "PayrollEntry", sep, "make_bank_entry", json!({})).await, "nothing is left to pay");
    // October's income tax counts the corrected September, not the slip it replaced: Ben's is Dev's.
    let o_dev = slip_of(&dev, "2026-10-01").await;
    assert_eq!(amount(&o_ben, "deductions", "IT"), amount(&o_dev, "deductions", "IT"));
    assert!(amount(&o_ben, "deductions", "IT") > Decimal::ZERO);

    // ───────────── an off-cycle bonus between two regular runs ─────────────
    // Ben's 20,000 is paid on 10 November off-cycle, its full tax with it; Dev's with November's pay,
    // marked to have its full tax deducted then.
    extra(&ben, "20000", "2026-11-10", true).await;
    t.ins_submit(
        &pm,
        "AdditionalSalary",
        json!({"employee": dev["id"], "salary_component": bonus["id"], "amount": "20000", "payroll_date": "2026-11-30", "deduct_full_tax": true}),
    )
    .await;
    let off = make_run("2026-11-10", "2026-11-10", true).await;
    let off_run = t.get("PayrollEntry", off).await;
    assert_eq!((off_run["end_date"].clone(), off_run["employees"].as_array().unwrap().len()), (json!("2026-11-10"), 1), "only Ben has something named for it");
    submit_slips(off).await;
    let b_off = t.get("SalarySlip", uid(&t.one("SalarySlip", json!({"employee": ben["id"], "off_cycle": true})).await)).await;
    assert_eq!((b_off["start_date"].clone(), b_off["end_date"].clone(), dec(&b_off["gross_pay"])), (json!("2026-11-10"), json!("2026-11-10"), n("20000")));
    assert_eq!(b_off["earnings"].as_array().unwrap().len(), 1, "the bonus alone: no regular pay");
    assert!(b_off["employer_contributions"].as_array().unwrap().is_empty());
    let off_tax = amount(&b_off, "deductions", "IT");
    assert!(off_tax > Decimal::ZERO, "the tax the bonus brings, taken with it");
    let (rows, total) = file(off).await;
    assert_eq!((rows.len(), total), (1, net(&b_off)));
    assert_eq!(pay(off).await, total);
    assert_eq!(payable().await, Decimal::ZERO);

    // ───────────── November: Chen's salary held ─────────────
    let dia = hire("Dia", "60000", json!({})).await;
    let nov = make_run("2026-11-01", "2026-11-30", false).await;
    submit_slips(nov).await;
    let n_ben = slip_of(&ben, "2026-11-01").await;
    assert_eq!(amount(&n_ben, "earnings", "BON"), Decimal::ZERO, "the off-cycle bonus is not paid again");
    // The year's tax: Ben's off-cycle bonus and November together are Dev's November.
    let n_dev = slip_of(&dev, "2026-11-01").await;
    assert_eq!(off_tax + amount(&n_ben, "deductions", "IT"), amount(&n_dev, "deductions", "IT"));
    let reg = t.report(&pm, "salary_register", &[("from_date", "2026-11-01"), ("to_date", "2026-11-30")]).await.expect("register");
    assert_eq!(reg["rows"].as_array().unwrap().len(), 6, "five regular slips and the off-cycle one");
    let n_chen = slip_of(&chen, "2026-11-01").await;
    refused(t.k.run_action(&pm, "SalarySlip", uid(&n_chen), "hold_salary", json!({})).await, "reason");
    t.act(&pm, "SalarySlip", uid(&n_chen), "hold_salary", json!({"reason": "Bank account being changed"})).await;
    let held = t.get("SalarySlip", uid(&n_chen)).await;
    assert_eq!((held["held"].clone(), held["hold_reason"].clone()), (json!(true), json!("Bank account being changed")));
    let run = t.get("PayrollEntry", nov).await;
    assert_eq!(run["employees"].as_array().unwrap().iter().find(|r| r["employee"] == chen["id"]).unwrap()["held"], json!(true));
    let (rows, total) = file(nov).await;
    assert!(!rows.contains_key("Chen Test") && rows.len() == 4, "{rows:?}");
    assert_eq!(pay(nov).await, total);
    assert_eq!(payable().await, -net(&n_chen), "accrued, not paid");
    assert_eq!(t.get("PayrollEntry", nov).await["status"], json!("Slips Submitted"));
    refused(t.k.run_action(&pm, "PayrollEntry", nov, "make_bank_entry", json!({})).await, "Chen Test's salary is held");

    // ───────────── December: released, paid with December's bank payment; Dia's held as she leaves ─────────────
    let dec_run = make_run("2026-12-01", "2026-12-31", false).await;
    submit_slips(dec_run).await;
    t.act(&pm, "SalarySlip", uid(&n_chen), "release_salary", json!({})).await;
    let d_chen = slip_of(&chen, "2026-12-01").await;
    let d_dia = slip_of(&dia, "2026-12-01").await;
    t.act(&pm, "SalarySlip", uid(&d_dia), "hold_salary", json!({"reason": "Assets not returned"})).await;
    let (rows, total) = file(dec_run).await;
    assert_eq!(rows["Chen Test"], net(&n_chen) + net(&d_chen), "November released with December");
    assert!(!rows.contains_key("Dia Test"));
    assert_eq!(pay(dec_run).await, total);
    assert_eq!(payable().await, -net(&d_dia));
    assert_eq!(t.get("PayrollEntry", nov).await["status"], json!("Paid"));
    refused(t.k.run_action(&pm, "PayrollEntry", nov, "make_bank_entry", json!({})).await, "nothing is left to pay");
    // Dia leaves on 31 December: her statement pays the salary held.
    let sep_doc = t
        .ins_submit(
            &hr,
            "EmployeeSeparation",
            json!({"employee": dia["id"], "reason": "Resignation", "resignation_letter_date": "2026-12-01", "relieving_date": "2026-12-31", "shortfall_settlement": "Waive"}),
        )
        .await;
    let fnf = t.act(&hr, "EmployeeSeparation", uid(&sep_doc), "make_full_and_final", json!({})).await;
    let fnf = t.get("FullAndFinalStatement", vid(&fnf)).await;
    let lines: Vec<(String, Decimal)> =
        fnf["payables"].as_array().unwrap().iter().map(|r| (r["reference_type"].as_str().unwrap_or("").to_string(), dec(&r["amount"]))).collect();
    assert_eq!(lines, vec![("Payroll Salary".to_string(), net(&d_dia))], "{fnf:?}");
    t.submit(&hr, "FullAndFinalStatement", uid(&fnf)).await;
    let je = t.act(&hr, "FullAndFinalStatement", uid(&fnf), "make_payment_entry", json!({})).await;
    t.submit(&acct, "JournalEntry", vid(&je)).await;
    assert_eq!(payable().await, Decimal::ZERO);
    assert_eq!(dec(&t.get("SalarySlip", uid(&d_dia)).await["paid_amount"]), net(&d_dia));
    assert_eq!(t.get("PayrollEntry", dec_run).await["status"], json!("Paid"), "paid by her statement");
    refused(t.k.run_action(&pm, "PayrollEntry", dec_run, "make_bank_entry", json!({})).await, "nothing is left to pay");

    // ───────────── a whole run with a corrected slip, cancelled ─────────────
    let before: Vec<Decimal> = {
        let mut v = Vec::new();
        for a in ["Salaries", "Provident Fund Payable", "Withholding Tax Payable", "Employer PF Payable", "Employer PF Cost", "Payroll Payable"] {
            v.push(t.gl(a).await);
        }
        v
    };
    let jan = make_run("2027-01-01", "2027-01-31", false).await;
    submit_slips(jan).await;
    let j_asha = slip_of(&asha, "2027-01-01").await;
    let fix = t.act(&pm, "SalarySlip", uid(&j_asha), "make_correction", json!({})).await;
    extra(&asha, "3000", "2027-01-31", false).await;
    let j_fixed = t.submit(&pm, "SalarySlip", vid(&fix)).await;
    assert!(net(&j_fixed) > net(&j_asha));
    // Asha's pay stays on her cost centre through each correction.
    let on_ops: Decimal = {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        sqlx::query_scalar(
            "select coalesce(sum(l.debit - l.credit), 0) from journal_line l join e_account a on a.tenant_id = l.tenant_id and a.id = l.account_id \
             where l.tenant_id = $1 and a.account_name = 'Salaries' and l.cost_center_id = $2",
        )
        .bind(t.tenant)
        .bind(uid(&ops))
        .fetch_one(&mut *tx)
        .await
        .unwrap()
    };
    let hers: Decimal = t.list(&t.admin, "SalarySlip", json!({"employee": asha["id"], "docstatus": 1})).await.iter().map(|s| dec(&s["gross_pay"])).sum();
    assert_eq!(on_ops, hers);
    t.k.cancel(&pm, "PayrollEntry", jan, None).await.expect("cancel January");
    for (a, was) in
        ["Salaries", "Provident Fund Payable", "Withholding Tax Payable", "Employer PF Payable", "Employer PF Cost", "Payroll Payable"].iter().zip(before)
    {
        assert_eq!(t.gl(a).await, was, "{a}");
    }
    assert!(t.list(&t.admin, "SalarySlip", json!({"payroll_entry": jan.to_string(), "docstatus": 1})).await.is_empty());

    // ───────────── January again, paid by the company's own entry, not from here ─────────────
    extra(&ben, "4000", "2027-01-30", false).await;
    // Dev is paid with January the 1,000 Ben's correction adds.
    extra(&dev, "4000", "2027-01-30", false).await;
    extra(&dev, "1000", "2027-01-31", false).await;
    let jan = make_run("2027-01-01", "2027-01-31", false).await;
    submit_slips(jan).await;
    let jan_total = dec(&t.get("PayrollEntry", jan).await["total_net_pay"]);
    let elsewhere = |reference: &'static str| {
        let (t, pm) = (&t, &pm);
        async move { t.act(pm, "PayrollEntry", jan, "record_payment_elsewhere", json!({"posting_date": "2027-02-01", "reference": reference})).await }
    };
    elsewhere("JV-OLD-1").await;
    t.act(&pm, "PayrollEntry", jan, "undo_payment_elsewhere", json!({})).await;
    assert_eq!(t.get("PayrollEntry", jan).await["status"], json!("Slips Submitted"), "undone while nothing took it over");
    elsewhere("JV-2027-014").await;
    let run = t.get("PayrollEntry", jan).await;
    assert_eq!(
        (run["status"].clone(), run["paid_elsewhere_reference"].clone(), dec(&run["paid_elsewhere_amount"])),
        (json!("Paid"), json!("JV-2027-014"), jan_total)
    );
    assert_eq!(payable().await, -jan_total, "nothing is posted: the company's own entry pays it");
    refused(t.k.run_action(&pm, "PayrollEntry", jan, "make_bank_entry", json!({})).await, "recorded as paid elsewhere (JV-2027-014, 2027-02-01)");
    // The company's own entry.
    let own = t
        .ins(
            &acct,
            "JournalEntry",
            json!({"company": t.c(), "posting_date": "2027-02-01", "entry_type": "Journal Entry", "remark": "Salaries January, JV-2027-014",
                   "accounts": [{"account": t.account("Payroll Payable").await, "debit": money(jan_total)}, {"account": t.account("Primary Bank").await, "credit": money(jan_total)}]}),
        )
        .await;
    t.submit(&acct, "JournalEntry", uid(&own)).await;
    assert_eq!(payable().await, Decimal::ZERO);
    // Ben's January corrected after it: only the difference is owed.
    let j_ben = slip_of(&ben, "2027-01-01").await;
    let fix = t.act(&pm, "SalarySlip", uid(&j_ben), "make_correction", json!({})).await;
    extra(&ben, "1000", "2027-01-31", false).await;
    let j_fixed = t.submit(&pm, "SalarySlip", vid(&fix)).await;
    assert_eq!(dec(&j_fixed["paid_amount"]), net(&j_ben), "what was paid elsewhere");
    let owed_jan = net(&j_fixed) - net(&j_ben);
    assert_eq!(payable().await, -owed_jan);
    refused(t.k.run_action(&pm, "PayrollEntry", jan, "undo_payment_elsewhere", json!({})).await, "can no longer be undone");

    // ───────────── February and March by bank: the year's tax agrees with Dev's ─────────────
    let feb = make_run("2027-02-01", "2027-02-28", false).await;
    submit_slips(feb).await;
    let (rows, total) = file(feb).await;
    assert_eq!(rows["Ben Test"], net(&slip_of(&ben, "2027-02-01").await) + owed_jan, "February and what January still owed him");
    assert_eq!(pay(feb).await, total);
    let mar = make_run("2027-03-01", "2027-03-31", false).await;
    submit_slips(mar).await;
    let total = file(mar).await.1;
    assert_eq!(pay(mar).await, total);
    assert_eq!(payable().await, Decimal::ZERO);
    let year = |e: &Doc| {
        let t = &t;
        let e = e["id"].clone();
        async move {
            let slips = t.list(&t.admin, "SalarySlip", json!({"employee": e, "docstatus": 1})).await;
            (slips.iter().map(|s| dec(&s["taxable_earnings"])).sum::<Decimal>(), slips.iter().map(|s| dec(&s["income_tax_deducted"])).sum::<Decimal>())
        }
    };
    let (ben_year, dev_year) = (year(&ben).await, year(&dev).await);
    assert_eq!(ben_year, dev_year, "the same pay, the same year's tax, to the cent");
    assert!(ben_year.1 > Decimal::ZERO);
}

/// Asha's March salary, held and released, is owed by March's run and carried into April's, so both
/// runs' payments list it. March's (its bank entry, or with `elsewhere` a payment recorded as made
/// elsewhere) is made in a transaction left open; April's bank entry is submitted meanwhile, reads the
/// salary as owed and waits on March's; March's commits. The salary is paid once and April's entry is
/// refused. Two bank entries numbered from one counter wait for each other's number before they read
/// what they pay, so March's is dated in the fiscal year before April's.
async fn carried_scenario(elsewhere: bool) {
    let slug = if elsewhere { "hrcarry2" } else { "hrcarry1" };
    let t = T::new(slug).await;
    // April 2027 is in the year after the company's current one: its bank entry is dated there.
    t.ins(&t.admin, "FiscalYear", json!({"year_name": "2027-28", "company": t.c(), "start_date": "2027-04-01", "end_date": "2028-03-31"})).await;
    let pm = t.user(&format!("pm@{slug}.test"), &["Payroll Manager"]).await;
    let acct = t.user(&format!("acct@{slug}.test"), &["Accounts Manager"]).await;
    let flat = t
        .ins(
            &pm,
            "SalaryComponent",
            json!({"component_name": "Flat Pay", "abbr": "FLAT", "component_type": "Earning", "amount": "30000", "depends_on_payment_days": false}),
        )
        .await;
    let st = t
        .ins_submit(
            &pm,
            "SalaryStructure",
            json!({"structure_name": "Flat", "company": t.c(), "payroll_frequency": "Monthly", "earnings": [{"salary_component": flat["id"]}]}),
        )
        .await;
    let asha = t.employee("Asha", json!({})).await;
    t.ins_submit(&pm, "SalaryStructureAssignment", json!({"employee": asha["id"], "salary_structure": st["id"], "from_date": "2026-04-01", "base": "30000"}))
        .await;
    let make_run = |start: &'static str, end: &'static str| {
        let (t, pm) = (&t, &pm);
        async move {
            let pe = t.ins(pm, "PayrollEntry", json!({"company": t.c(), "posting_date": end, "start_date": start, "end_date": end})).await;
            let id = vid(&t.act(pm, "PayrollEntry", uid(&pe), "get_employees", json!({})).await);
            t.submit(pm, "PayrollEntry", id).await;
            t.act(pm, "PayrollEntry", id, "create_salary_slips", json!({})).await;
            t.act(pm, "PayrollEntry", id, "submit_salary_slips", json!({})).await;
            id
        }
    };
    let bank_entry = |pe: Uuid, on: &'static str| {
        let (t, pm) = (&t, &pm);
        async move { vid(&t.act(pm, "PayrollEntry", pe, "make_bank_entry", json!({"posting_date": on})).await) }
    };
    let march = make_run("2027-03-01", "2027-03-31").await;
    let salary = uid(&t.one("SalarySlip", json!({"payroll_entry": march.to_string()})).await);
    t.act(&pm, "SalarySlip", salary, "hold_salary", json!({"reason": "Bank account being changed"})).await;
    t.act(&pm, "SalarySlip", salary, "release_salary", json!({})).await;
    let april = make_run("2027-04-01", "2027-04-30").await;
    let april_entry = bank_entry(april, "2027-04-30").await;
    let march_entry = if elsewhere { None } else { Some(bank_entry(march, "2027-03-31").await) };

    let mut first = t.k.db.tenant_tx(t.tenant).await.unwrap();
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()").fetch_one(&mut *first).await.unwrap();
    if let Some(je) = march_entry {
        t.k.submit_tx(&acct, &mut first, "JournalEntry", je, None).await.expect("March's bank entry");
    } else {
        let on = json!({"posting_date": "2027-03-31", "reference": "Bank statement, 31 March"});
        t.k.run_action_tx(&pm, &mut first, "PayrollEntry", march, "record_payment_elsewhere", &on).await.expect("March paid elsewhere");
    }
    let (k, who) = (t.k.clone(), acct.clone());
    let second = tokio::spawn(async move { k.submit(&who, "JournalEntry", april_entry, None).await });
    // Once it waits on a lock March's payment holds, April's entry has read what it pays.
    let mut polls = 0;
    while !sqlx::query_scalar::<_, bool>("select exists (select 1 from pg_stat_activity where $1 = any(pg_blocking_pids(pid)))")
        .bind(pid)
        .fetch_one(&t.k.db.pool)
        .await
        .unwrap()
    {
        polls += 1;
        assert!(polls < 500, "April's bank entry never waited on March's payment");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    first.commit().await.unwrap();
    let second = second.await.unwrap();
    let paid: Decimal = {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        sqlx::query_scalar("select coalesce(sum(amount), 0) from pay_salary_payment where tenant_id = $1 and salary_slip = $2")
            .bind(t.tenant)
            .bind(salary)
            .fetch_one(&mut *tx)
            .await
            .unwrap()
    };
    assert_eq!(paid, n("30000"), "Asha's March salary is paid once");
    refused(second, "settled meanwhile");
    let again = t.submit(&acct, "JournalEntry", bank_entry(april, "2027-04-30").await).await;
    let pays: Decimal = again["accounts"].as_array().unwrap().iter().map(|l| dec(&l["debit"])).sum();
    assert_eq!(pays, n("30000"), "made again, April's bank entry pays April's salary alone");
}

// ───────────────────────────── arrears ─────────────────────────────

/// A revision backdated three months, for an employee paid all along and for one who joined in the
/// middle of the first of them; upward and downward, paid off-cycle and with the next slip, made
/// again, a period corrected after its arrears were paid, and a revision withdrawn before its arrears
/// were paid. The year's income tax agrees with the same pay given without a backdate.
async fn arrears_scenario() {
    let t = T::new("hrarr").await;
    let pm = t.user("pm@hrarr.test", &["Payroll Manager"]).await;
    let comp = |abbr: &str| {
        let t = &t;
        let abbr = abbr.to_string();
        async move { t.one("SalaryComponent", json!({"abbr": abbr})).await }
    };
    let (bs, hra, sa, it) = (comp("BS").await, comp("HRA").await, comp("SA").await, comp("IT").await);
    let account = |name: &str, root: &str| json!({"account_name": name, "company": t.c(), "root_type": root});
    let pf_acc = t.ins(&t.admin, "Account", account("Provident Fund Payable", "Liability")).await;
    let epf_acc = t.ins(&t.admin, "Account", account("Employer PF Payable", "Liability")).await;
    t.k.update(&pm, "SalaryComponent", uid(&it), obj(json!({"accounts": [{"company": t.c(), "account": t.account("Withholding Tax Payable").await}]})), None)
        .await
        .unwrap();
    let pf = t
        .ins(
            &pm,
            "SalaryComponent",
            json!({"component_name": "Provident Fund 12", "abbr": "PFX", "component_type": "Deduction", "amount_based_on_formula": true, "formula": "BS * 0.12",
                   "depends_on_payment_days": false, "exempted_from_income_tax": true, "accounts": [{"company": t.c(), "account": pf_acc["id"]}]}),
        )
        .await;
    let epf = t
        .ins(
            &pm,
            "SalaryComponent",
            json!({"component_name": "Employer PF 12", "abbr": "EPFX", "component_type": "Employer Contribution", "amount_based_on_formula": true,
                   "formula": "BS * 0.12", "depends_on_payment_days": false, "accounts": [{"company": t.c(), "account": epf_acc["id"]}]}),
        )
        .await;
    let line = |c: &Doc| json!({"salary_component": c["id"]});
    let st = t
        .ins_submit(
            &pm,
            "SalaryStructure",
            json!({"structure_name": "Standard", "company": t.c(), "payroll_frequency": "Monthly", "earnings": [line(&bs), line(&hra), line(&sa)],
                   "deductions": [line(&pf), line(&it)], "employer_contributions": [line(&epf)]}),
        )
        .await;
    let slab = t
        .ins(&pm, "IncomeTaxSlab", json!({"slab_name": "New Regime", "effective_from": "2026-04-01", "standard_tax_exemption_amount": "75000",
            "slabs": [{"from_amount": "0", "to_amount": "400000", "percent_deduction": "0"}, {"from_amount": "400000", "to_amount": "800000", "percent_deduction": "5"},
                      {"from_amount": "800000", "to_amount": "1200000", "percent_deduction": "10"}, {"from_amount": "1200000", "to_amount": "0", "percent_deduction": "15"}]}))
        .await;
    t.ins(&pm, "PayrollPeriod", json!({"period_name": "FY 2026-27", "company": t.c(), "start_date": "2026-04-01", "end_date": "2027-03-31"})).await;
    let assign = |e: &Doc, from: &str, base: &str| {
        let (t, pm) = (&t, &pm);
        let v = json!({"employee": e["id"], "salary_structure": st["id"], "from_date": from, "base": base, "income_tax_slab": slab["id"]});
        async move { t.ins_submit(pm, "SalaryStructureAssignment", v).await }
    };
    let months: Vec<(String, String)> = (0..12)
        .map(|i| {
            let first = chrono::NaiveDate::from_ymd_opt(2026, 4, 1).unwrap().checked_add_months(chrono::Months::new(i)).unwrap();
            let last = first.checked_add_months(chrono::Months::new(1)).unwrap() - chrono::Duration::days(1);
            (first.to_string(), last.to_string())
        })
        .collect();
    let draft = |e: &Doc, m: usize| {
        let (t, pm, e, (from, to)) = (&t, &pm, e["id"].clone(), months[m].clone());
        async move { t.ins(pm, "SalarySlip", json!({"employee": e, "start_date": from, "end_date": to})).await }
    };
    let slip = |e: &Doc, m: usize| {
        let (t, pm, e, (from, to)) = (&t, &pm, e["id"].clone(), months[m].clone());
        async move { t.ins_submit(pm, "SalarySlip", json!({"employee": e, "start_date": from, "end_date": to})).await }
    };
    let amount = |s: &Doc, table: &str, abbr: &str| {
        s[table].as_array().unwrap().iter().find(|r| r["abbr"] == json!(abbr)).map(|r| dec(&r["amount"])).unwrap_or_default()
    };
    let arrears = |s: &Doc| -> Vec<(String, String, Decimal)> {
        s["arrears"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["period_start"].as_str().unwrap().to_string(), r["abbr"].as_str().unwrap().to_string(), dec(&r["amount"])))
            .collect()
    };
    let tax = |s: &Doc| amount(s, "deductions", "IT");

    // Raj is paid 40,000 from April; in October his raise to 50,000 from July is entered. Tom had the
    // same raise entered on time.
    let raj = t.employee("Raj", json!({})).await;
    let tom = t.employee("Tom", json!({})).await;
    assign(&raj, "2026-04-01", "40000").await;
    assign(&tom, "2026-04-01", "40000").await;
    assign(&tom, "2026-07-01", "50000").await;
    let (mut year_raj, mut year_tom) = (Vec::new(), Vec::new());
    for m in 0..6 {
        year_raj.push(slip(&raj, m).await);
        year_tom.push(slip(&tom, m).await);
    }
    let salaries = t.gl("Salaries").await;
    let rev = assign(&raj, "2026-07-01", "50000").await;

    // Paid off-cycle on 10 October: each of July, August and September as paid (BS 20,000 → 25,000,
    // HRA 40% of it, SA the rest; the provident fund and the employer's share on BS).
    let off = |e: &Doc| {
        let (t, pm) = (&t, &pm);
        let v = json!({"employee": e["id"], "start_date": "2026-10-10", "off_cycle": true});
        async move { t.ins(pm, "SalarySlip", v).await }
    };
    let first = off(&raj).await;
    assert_eq!(first["end_date"], json!("2026-10-10"));
    let per = |abbr: &str, each: &str| -> Vec<(String, String, Decimal)> { (3..6).map(|m| (months[m].0.clone(), abbr.to_string(), n(each))).collect() };
    let mut want: Vec<(String, String, Decimal)> = [per("BS", "5000"), per("HRA", "2000"), per("SA", "3000"), per("PFX", "600"), per("EPFX", "600")].concat();
    want.sort();
    let mut got = arrears(&first);
    got.sort();
    assert_eq!(got, want);
    assert_eq!(
        (amount(&first, "earnings", "BS"), amount(&first, "deductions", "PFX"), amount(&first, "employer_contributions", "EPFX"), dec(&first["gross_pay"])),
        (n("15000"), n("1800"), n("1800"), n("30000"))
    );
    assert_eq!(first["arrears"][0]["salary_structure_assignment"], rev["id"]);
    // Made again: the same, once.
    t.k.delete(&pm, "SalarySlip", uid(&first), None).await.unwrap();
    let paid_off = t.submit(&pm, "SalarySlip", uid(&off(&raj).await)).await;
    let mut again = arrears(&paid_off);
    again.sort();
    assert_eq!(again, want);
    assert_eq!(t.gl("Salaries").await, salaries + n("30000") + n("1800"), "posted as pay, and the employer's share as its cost");
    assert_eq!(
        t.gl("Employer PF Payable").await,
        -(year_raj.iter().chain(year_tom.iter()).map(|s| amount(s, "employer_contributions", "EPFX")).sum::<Decimal>() + n("1800"))
    );
    // Taxed when paid: the tax the 28,200 more taxable brings to the year.
    assert_eq!(dec(&paid_off["taxable_earnings"]), n("28200"));
    assert!(tax(&paid_off) > Decimal::ZERO);
    refused(t.k.cancel(&pm, "SalaryStructureAssignment", uid(&rev), None).await, "computed from this assignment");

    // October and after pay none again; a period made again after its arrears were paid counts them.
    let oct = slip(&raj, 6).await;
    assert!(arrears(&oct).is_empty() && amount(&oct, "earnings", "BS") == n("25000"), "{:?}", arrears(&oct));
    let aug = year_raj[4].clone();
    t.k.cancel(&pm, "SalarySlip", uid(&aug), None).await.expect("August cancelled");
    let aug_again = slip(&raj, 4).await;
    assert_eq!(amount(&aug_again, "earnings", "BS"), n("20000"), "25,000 less the 5,000 paid as arrears");
    assert_eq!((dec(&aug_again["gross_pay"]), dec(&aug_again["net_pay"]) + tax(&aug_again)), (dec(&aug["gross_pay"]), dec(&aug["net_pay"]) + tax(&aug)));
    year_raj[4] = aug_again;
    year_raj.push(paid_off);
    year_raj.push(oct);
    let nov = slip(&raj, 7).await;
    assert!(arrears(&nov).is_empty(), "{:?}", arrears(&nov));
    year_raj.push(nov);
    for m in 6..12 {
        year_tom.push(slip(&tom, m).await);
    }
    for m in 8..12 {
        year_raj.push(slip(&raj, m).await);
    }
    // The year: the same pay, the same taxable income and the same tax as Tom's.
    let total = |list: &[Doc], f: &str| list.iter().map(|s| dec(&s[f])).sum::<Decimal>();
    assert_eq!((total(&year_raj, "gross_pay"), total(&year_raj, "taxable_earnings")), (total(&year_tom, "gross_pay"), total(&year_tom, "taxable_earnings")));
    assert_eq!(year_raj.iter().map(tax).sum::<Decimal>(), year_tom.iter().map(tax).sum::<Decimal>());
    assert!(year_tom.iter().map(tax).sum::<Decimal>() > Decimal::ZERO);

    // Ria joined on 16 July at 40,000. A raise to 45,000 is entered by mistake and withdrawn before
    // anything paid it; then her pay is lowered to 30,000 from 20 July, which counts for all of July
    // (as a slip made now for July would), on the 16 days she was paid for.
    let ria = t.employee("Ria", json!({"date_of_joining": "2026-07-16"})).await;
    assign(&ria, "2026-07-16", "40000").await;
    let july = slip(&ria, 3).await;
    assert_eq!((dec(&july["payment_days"]), amount(&july, "earnings", "BS")), (n("16"), n("10322.58")));
    slip(&ria, 4).await;
    slip(&ria, 5).await;
    let wrong = assign(&ria, "2026-07-20", "45000").await;
    let oct = draft(&ria, 6).await;
    assert_eq!(arrears(&oct).len(), 15, "three periods, five components");
    t.k.cancel(&pm, "SalaryStructureAssignment", uid(&wrong), None).await.expect("withdrawn");
    let oct = t.k.update(&pm, "SalarySlip", uid(&oct), obj(json!({})), None).await.unwrap();
    assert!(arrears(&oct).is_empty(), "nothing left behind");
    assign(&ria, "2026-07-20", "30000").await;
    let oct = t.submit(&pm, "SalarySlip", uid(&oct)).await;
    let bs_arrears: Vec<(String, Decimal)> = arrears(&oct).into_iter().filter(|a| a.1 == "BS").map(|a| (a.0, a.2)).collect();
    assert_eq!(
        bs_arrears,
        vec![("2026-07-01".to_string(), n("7741.94") - n("10322.58")), ("2026-08-01".to_string(), n("-5000")), ("2026-09-01".to_string(), n("-5000"))]
    );
    assert_eq!(amount(&oct, "earnings", "BS"), n("15000") - n("2580.64") - n("10000"), "October's 15,000 less what July to September paid too much");
    let row = oct["earnings"].as_array().unwrap().iter().find(|r| r["abbr"] == json!("BS")).unwrap().clone();
    assert_eq!(dec(&row["arrears_amount"]), n("-12580.64"));
    assert!(arrears(&slip(&ria, 7).await).is_empty());

    // An off-cycle run finds who has arrears due: Uma, whose raise from May is entered after June was
    // paid; not Raj or Ria, whose arrears are paid, nor Tom.
    let uma = t.employee("Uma", json!({})).await;
    assign(&uma, "2026-04-01", "40000").await;
    for m in 0..3 {
        slip(&uma, m).await;
    }
    assign(&uma, "2026-05-01", "50000").await;
    let pe = t.ins(&pm, "PayrollEntry", json!({"company": t.c(), "posting_date": "2026-07-10", "start_date": "2026-07-10", "off_cycle": true})).await;
    let pe = t.act(&pm, "PayrollEntry", uid(&pe), "get_employees", json!({})).await;
    let listed: Vec<Value> = pe["employees"].as_array().unwrap().iter().map(|r| r["employee"].clone()).collect();
    assert_eq!(listed, vec![uma["id"].clone()]);
    t.submit(&pm, "PayrollEntry", vid(&pe)).await;
    t.act(&pm, "PayrollEntry", vid(&pe), "create_salary_slips", json!({})).await;
    let hers = t.one("SalarySlip", json!({"employee": uma["id"], "off_cycle": true}));
    let hers = t.get("SalarySlip", uid(&hers.await)).await;
    assert_eq!(arrears(&hers).iter().filter(|a| a.1 == "BS").map(|a| a.2).sum::<Decimal>(), n("10000"), "May and June");
}

fn money(v: Decimal) -> String {
    v.to_string()
}

// ───────────────────────────── 0.11.0: changes after payroll, loans, pay that repeats ─────────────────────────────

/// A workspace paying flat monthly salaries (every day of a month a working day, so a day is a
/// thirtieth of September's pay), with income tax, a payroll manager, an HR manager and an accountant.
struct P {
    t: T,
    pm: Ctx,
    hr: Ctx,
    acct: Ctx,
    st: Doc,
    slab: Doc,
}

impl P {
    async fn new(slug: &str) -> P {
        let t = T::new(slug).await;
        let pm = t.user(&format!("pm@{slug}.test"), &["Payroll Manager"]).await;
        let hr = t.user(&format!("hr@{slug}.test"), &["HR Manager"]).await;
        let acct = t.user(&format!("acct@{slug}.test"), &["Accounts Manager"]).await;
        let flat = t
            .ins(
                &pm,
                "SalaryComponent",
                json!({"component_name": "Flat Pay", "abbr": "FLAT", "component_type": "Earning", "amount_based_on_formula": true,
                       "formula": "base", "depends_on_payment_days": true, "is_tax_applicable": true}),
            )
            .await;
        let it = t.one("SalaryComponent", json!({"abbr": "IT"})).await;
        t.k.update(
            &pm,
            "SalaryComponent",
            uid(&it),
            obj(json!({"accounts": [{"company": t.c(), "account": t.account("Withholding Tax Payable").await}]})),
            None,
        )
        .await
        .unwrap();
        let st = t
            .ins_submit(
                &pm,
                "SalaryStructure",
                json!({"structure_name": "Flat", "company": t.c(), "payroll_frequency": "Monthly", "earnings": [{"salary_component": flat["id"]}],
                       "deductions": [{"salary_component": it["id"]}]}),
            )
            .await;
        let slab = t
            .ins(&pm, "IncomeTaxSlab", json!({"slab_name": "New Regime", "effective_from": "2026-04-01", "standard_tax_exemption_amount": "75000",
                "slabs": [{"from_amount": "0", "to_amount": "400000", "percent_deduction": "0"}, {"from_amount": "400000", "to_amount": "800000", "percent_deduction": "5"},
                          {"from_amount": "800000", "to_amount": "0", "percent_deduction": "10"}]}))
            .await;
        t.ins(&pm, "PayrollPeriod", json!({"period_name": "FY 2026-27", "company": t.c(), "start_date": "2026-04-01", "end_date": "2027-03-31"})).await;
        P { t, pm, hr, acct, st, slab }
    }

    async fn hire(&self, first: &str, base: &str) -> Doc {
        let e = self.t.employee(first, json!({"bank_name": "HDFC", "bank_account_no": format!("00{}", first.len() * 1111), "ifsc_code": "HDFC0000001"})).await;
        self.t
            .ins_submit(
                &self.pm,
                "SalaryStructureAssignment",
                json!({"employee": e["id"], "salary_structure": self.st["id"], "from_date": "2026-04-01", "base": base, "income_tax_slab": self.slab["id"]}),
            )
            .await;
        e
    }

    /// A payroll run of the period with its slips made (and submitted when `submit`).
    async fn run(&self, start: &str, end: &str, submit: bool) -> Uuid {
        let pe = self.t.ins(&self.pm, "PayrollEntry", json!({"company": self.t.c(), "posting_date": end, "start_date": start, "end_date": end})).await;
        let id = vid(&self.t.act(&self.pm, "PayrollEntry", uid(&pe), "get_employees", json!({})).await);
        self.t.submit(&self.pm, "PayrollEntry", id).await;
        self.t.act(&self.pm, "PayrollEntry", id, "create_salary_slips", json!({})).await;
        if submit {
            self.t.act(&self.pm, "PayrollEntry", id, "submit_salary_slips", json!({})).await;
        }
        id
    }

    /// The employee's live regular slip of the period starting on `start`.
    async fn slip(&self, e: &Doc, start: &str) -> Doc {
        let rows = self.t.list(&self.t.admin, "SalarySlip", json!({"employee": e["id"], "start_date": start, "off_cycle": false})).await;
        let live: Vec<&Doc> = rows.iter().filter(|r| r["docstatus"] != json!(2)).collect();
        assert_eq!(live.len(), 1, "{} {start}", e["first_name"]);
        self.t.get("SalarySlip", uid(live[0])).await
    }

    /// Corrects a submitted slip and submits the correction.
    async fn correct(&self, slip: &Doc) -> Doc {
        let fix = self.t.act(&self.pm, "SalarySlip", uid(slip), "make_correction", json!({})).await;
        self.t.submit(&self.pm, "SalarySlip", vid(&fix)).await
    }
}

fn amount_of(s: &Doc, table: &str, abbr: &str) -> Decimal {
    s[table].as_array().unwrap().iter().find(|r| r["abbr"] == json!(abbr)).map(|r| dec(&r["amount"])).unwrap_or_default()
}

/// What payroll dates "today" is the workspace's day, never UTC's. No clock is set: the workspace moves to a zone whose
/// day is not UTC's now, whatever the hour (Pago Pago before 10:00 UTC, Kiritimati after, as the platform's own suites
/// do), so a date taken from UTC is a day out. A salary held and released, and a slip of a posted run corrected, are
/// dated on its day, and so is the journal that takes the slip's share of the run back.
async fn workspace_day_scenario() {
    use chrono::Timelike;
    let mut p = P::new("hrday").await;
    let zone = if chrono::Utc::now().hour() < 10 { "Pacific/Pago_Pago" } else { "Pacific/Kiritimati" };
    p.t.k.update_tenant_settings(&p.t.admin, &obj(json!({"timezone": zone}))).await.expect("the workspace's zone");
    p.t.admin = p.t.k.load_ctx(p.t.tenant, p.t.admin.user, None, "it".into()).await.expect("admin");
    p.pm = p.t.k.load_ctx(p.t.tenant, p.pm.user, None, "it".into()).await.expect("payroll manager");
    let today = p.pm.today();
    assert_ne!(today, chrono::Utc::now().date_naive(), "{zone}'s day is not UTC's");
    let (asha, ben) = (p.hire("Asha", "30000").await, p.hire("Ben", "30000").await);
    p.run("2026-09-01", "2026-09-30", true).await;
    let (t, day) = (&p.t, json!(today.to_string()));

    let held = p.slip(&asha, "2026-09-01").await;
    t.act(&p.pm, "SalarySlip", uid(&held), "hold_salary", json!({"reason": "Papers awaited"})).await;
    t.act(&p.pm, "SalarySlip", uid(&held), "release_salary", json!({})).await;
    assert_eq!(t.get("SalarySlip", uid(&held)).await["released_on"], day, "released on the workspace's day");

    let slip = p.slip(&ben, "2026-09-01").await;
    let fix = t.act(&p.pm, "SalarySlip", uid(&slip), "make_correction", json!({})).await;
    assert_eq!(t.get("SalarySlip", vid(&fix)).await["posting_date"], day, "the correction is dated on the workspace's day");
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    let taken_back: Vec<chrono::NaiveDate> =
        sqlx::query_scalar("select posting_date from journal_entry where tenant_id = $1 and source_entity = 'SalarySlip' and source_id = $2")
            .bind(t.tenant)
            .bind(uid(&slip))
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    assert_eq!(taken_back, [today], "the slip's share of the run's accrual is taken back on the workspace's day");
}

/// An allowance paid with four months' pay, stopped after two; another carried on at a new amount;
/// the first month corrected after the stop; every other month; its full tax taken per occurrence.
async fn repeats_scenario() {
    let p = P::new("hrrep").await;
    let t = &p.t;
    let shift = t
        .ins(
            &p.pm,
            "SalaryComponent",
            json!({"component_name": "Shift Allowance", "abbr": "SHA", "component_type": "Earning", "depends_on_payment_days": false, "is_tax_applicable": true}),
        )
        .await;
    let (asha, ben, dev, chen) = (p.hire("Asha", "100000").await, p.hire("Ben", "100000").await, p.hire("Dev", "100000").await, p.hire("Chen", "100000").await);
    let repeat = |e: &Doc, amount: &str, from: &str, until: Option<&str>, every: i64, full_tax: bool| {
        let v = json!({"employee": e["id"], "salary_component": shift["id"], "amount": amount, "payroll_date": from, "recurring": true,
                       "to_date": until, "every": every, "deduct_full_tax": full_tax});
        let p = &p;
        async move { p.t.ins_submit(&p.pm, "AdditionalSalary", v).await }
    };
    // Asha's 3,000 for September to December, its full tax taken each time; Ben's 1,000 until stopped,
    // every month; Dev's 2,000 every other month. Chen is given Asha's as two one-offs marked the same.
    let a_shift = repeat(&asha, "3000", "2026-09-15", Some("2026-12-31"), 1, true).await;
    let b_shift = repeat(&ben, "1000", "2026-09-01", None, 1, false).await;
    repeat(&dev, "2000", "2026-09-01", None, 2, false).await;
    for day in ["2026-09-30", "2026-10-31"] {
        t.ins_submit(
            &p.pm,
            "AdditionalSalary",
            json!({"employee": chen["id"], "salary_component": shift["id"], "amount": "3000", "payroll_date": day, "deduct_full_tax": true}),
        )
        .await;
    }
    refused(
        t.try_ins(
            &p.pm,
            "AdditionalSalary",
            json!({"employee": asha["id"], "salary_component": shift["id"], "amount": "1", "payroll_date": "2026-09-01",
            "recurring": true, "off_cycle": true}),
        )
        .await,
        "not off-cycle",
    );

    for (start, end) in [("2026-09-01", "2026-09-30"), ("2026-10-01", "2026-10-31")] {
        p.run(start, end, true).await;
        let (a, c) = (p.slip(&asha, start).await, p.slip(&chen, start).await);
        assert_eq!((amount_of(&a, "earnings", "SHA"), amount_of(&p.slip(&ben, start).await, "earnings", "SHA")), (n("3000"), n("1000")), "{start}");
        // Its full tax per occurrence, as a one-off marked so has it.
        assert_eq!((amount_of(&a, "deductions", "IT"), dec(&a["net_pay"])), (amount_of(&c, "deductions", "IT"), dec(&c["net_pay"])), "{start}");
        assert!(amount_of(&a, "deductions", "IT") > amount_of(&p.slip(&ben, start).await, "deductions", "IT"));
    }
    let s_asha = p.slip(&asha, "2026-09-01").await;
    assert_eq!(amount_of(&p.slip(&dev, "2026-09-01").await, "earnings", "SHA"), n("2000"));
    assert_eq!(amount_of(&p.slip(&dev, "2026-10-01").await, "earnings", "SHA"), Decimal::ZERO, "every other month");
    refused(t.k.cancel(&p.pm, "AdditionalSalary", uid(&b_shift), None).await, "Stop or Change");

    // Stopped after two, and Ben's carried on at 1,500.
    let stop = t.act(&p.pm, "AdditionalSalary", uid(&a_shift), "stop_or_change", json!({})).await;
    assert!(stop["message"].as_str().unwrap().contains("2026-10-31"), "{stop}");
    assert_eq!(t.get("AdditionalSalary", uid(&a_shift)).await["to_date"], json!("2026-10-31"));
    refused(t.k.run_action(&p.pm, "AdditionalSalary", uid(&a_shift), "stop_or_change", json!({})).await, "for the last time");
    let changed = t.act(&p.pm, "AdditionalSalary", uid(&b_shift), "stop_or_change", json!({"amount": "1500"})).await;
    let b_new = t.get("AdditionalSalary", vid(&changed)).await;
    assert_eq!((b_new["payroll_date"].clone(), dec(&b_new["amount"]), b_new["recurring"].clone()), (json!("2026-11-01"), n("1500"), json!(true)));

    p.run("2026-11-01", "2026-11-30", true).await;
    assert_eq!(amount_of(&p.slip(&asha, "2026-11-01").await, "earnings", "SHA"), Decimal::ZERO, "stopped");
    assert_eq!(amount_of(&p.slip(&ben, "2026-11-01").await, "earnings", "SHA"), n("1500"));
    assert_eq!(amount_of(&p.slip(&dev, "2026-11-01").await, "earnings", "SHA"), n("2000"));
    // September corrected after the stop: it still pays the allowance of its period, once.
    let fixed = p.correct(&s_asha).await;
    assert_eq!((amount_of(&fixed, "earnings", "SHA"), dec(&fixed["net_pay"])), (n("3000"), dec(&s_asha["net_pay"])));
    let fixed_ben = p.correct(&p.slip(&ben, "2026-09-01").await).await;
    assert_eq!(amount_of(&fixed_ben, "earnings", "SHA"), n("1000"), "September at its own amount");
    p.run("2026-12-01", "2026-12-31", true).await;
    assert_eq!(amount_of(&p.slip(&asha, "2026-12-01").await, "earnings", "SHA"), Decimal::ZERO);
    assert_eq!(amount_of(&p.slip(&ben, "2026-12-01").await, "earnings", "SHA"), n("1500"));
    // Paid in September and October only.
    let mut total = Decimal::ZERO;
    for s in t.list(&t.admin, "SalarySlip", json!({"employee": asha["id"], "docstatus": 1})).await {
        total += amount_of(&t.get("SalarySlip", uid(&s)).await, "earnings", "SHA");
    }
    assert_eq!(total, n("6000"));
}

/// hr-8: benefit plans and enrolments. The numbers are the packet's tests (packets/hr-8/BRIEF.md §12).
async fn benefits_scenario() {
    let p = P::new("hrben").await;
    let t = &p.t;
    let me = t.user("asha@hrben.test", &["Employee"]).await;
    let him = t.user("ravi@hrben.test", &["Employee"]).await;
    let nia_u = t.user("nia@hrben.test", &["Employee"]).await;
    let (asha, ravi) = (p.hire("Asha", "100000").await, p.hire("Ravi", "100000").await);
    for (e, u) in [(&asha, "asha@hrben.test"), (&ravi, "ravi@hrben.test")] {
        t.k.update(&t.admin, "Employee", uid(e), obj(json!({"user": u})), None).await.expect("sign-in");
    }
    let owed = t.ins(&t.admin, "Account", json!({"account_name": "Health Plan Payable", "company": t.c(), "root_type": "Liability"})).await;
    let comp = |name: &str, abbr: &str, kind: &str| json!({"component_name": name, "abbr": abbr, "component_type": kind, "depends_on_payment_days": false, "accounts": [{"company": t.c(), "account": owed["id"]}]});
    let ded = t.ins(&p.pm, "SalaryComponent", comp("Health plan", "HP", "Deduction")).await;
    let er = t.ins(&p.pm, "SalaryComponent", comp("Health plan (employer)", "HPE", "Employer Contribution")).await;
    let plan = |name: &str, extra: Value| {
        let mut v = obj(json!({"plan_name": name, "company": t.c(), "plan_type": "Health", "coverage_from": "2026-09-01", "coverage_to": "2027-08-31",
                               "employee_contribution": "500", "deduction_component": ded["id"], "employer_contribution": "1500", "employer_component": er["id"],
                               "covers_dependants": true, "max_dependants": 3, "dependant_contribution": "200"}));
        v.extend(obj(extra));
        Value::Object(v)
    };
    refused(t.try_ins(&p.hr, "BenefitPlan", plan("Wrong", json!({"deduction_component": er["id"]}))).await, "component_type must be \"Deduction\"");
    let health = t.ins(&p.hr, "BenefitPlan", plan("Health", json!({}))).await;
    let kid = |name: &str| json!({"dependant_name": name, "relationship": "Child"});
    let mine = |e: &Doc, number: &Value| {
        let (t, e, number) = (t, e["id"].clone(), number.clone());
        async move {
            let mut out = Vec::new();
            for a in t.list(&t.admin, "AdditionalSalary", json!({"employee": e})).await {
                let a = t.get("AdditionalSalary", uid(&a)).await;
                if a["ref_docname"] == number {
                    out.push(a);
                }
            }
            out
        }
    };

    // 14. Dependants only where the plan covers them, and at most its number.
    let life = t
        .ins(
            &p.hr,
            "BenefitPlan",
            plan(
                "Life",
                json!({"plan_type": "Life", "covers_dependants": false, "employee_contribution": "100", "employer_contribution": "0",
                                                               "employer_component": null, "dependant_contribution": "0", "max_dependants": null}),
            ),
        )
        .await;
    refused(
        t.try_ins(&p.hr, "BenefitEnrolment", json!({"employee": asha["id"], "plan": life["id"], "dependants": [kid("Mira")]})).await,
        "does not cover dependants",
    );
    let four = json!([kid("A"), kid("B"), kid("C"), kid("D")]);
    refused(t.try_ins(&p.hr, "BenefitEnrolment", json!({"employee": asha["id"], "plan": health["id"], "dependants": four})).await, "at most 3");

    // 1. Asha enrols with two dependants: 500 + 2 × 200 from her, 1,500 from the employer, each one repeating additional salary.
    let en = t
        .ins(
            &p.hr,
            "BenefitEnrolment",
            json!({"employee": asha["id"], "plan": health["id"], "coverage_from": "2026-09-01", "dependants": [kid("Mira"), {"dependant_name": "Raj", "relationship": "Spouse or Partner"}]}),
        )
        .await;
    assert_eq!((dec(&en["employee_contribution"]), dec(&en["employer_contribution"]), en["status"].clone()), (n("900"), n("1500"), json!("Draft")));
    // 5. One draft or active enrolment per plan.
    refused(t.try_ins(&p.hr, "BenefitEnrolment", json!({"employee": asha["id"], "plan": health["id"]})).await, "already has a draft for this plan");
    t.submit(&p.hr, "BenefitEnrolment", uid(&en)).await;
    let en = t.get("BenefitEnrolment", uid(&en)).await;
    assert_eq!(en["status"], json!("Active"));
    let made = mine(&asha, &en["number"]).await;
    assert_eq!(made.len(), 2, "exactly two additional salaries for her enrolment");
    for (link, comp, amount) in [("deduction", &ded, "900"), ("employer_share", &er, "1500")] {
        let a = made.iter().find(|a| a["id"] == en[link]).unwrap_or_else(|| panic!("{link} linked"));
        assert_eq!(
            (a["salary_component"].clone(), dec(&a["amount"]), a["recurring"].clone(), a["to_date"].clone(), a["docstatus"].clone()),
            (comp["id"].clone(), n(amount), json!(true), json!("2027-08-31"), json!(1)),
            "{link}"
        );
    }
    refused(t.try_ins(&p.hr, "BenefitEnrolment", json!({"employee": asha["id"], "plan": health["id"]})).await, "is already enrolled in this plan");
    // 12. The plan's terms are fixed under a live enrolment; its description is not.
    refused(t.k.update(&p.hr, "BenefitPlan", uid(&health), obj(json!({"employee_contribution": "600"})), None).await, "make a new plan for new terms");
    t.k.update(&p.hr, "BenefitPlan", uid(&health), obj(json!({"description": "Family cover"})), None).await.expect("words may change");

    // 2. September's slip carries both: the deduction lowers net pay by 900, the employer's share does not touch it.
    p.run("2026-09-01", "2026-09-30", true).await;
    let (a_sep, r_sep) = (p.slip(&asha, "2026-09-01").await, p.slip(&ravi, "2026-09-01").await);
    assert_eq!((amount_of(&a_sep, "deductions", "HP"), amount_of(&a_sep, "employer_contributions", "HPE")), (n("900"), n("1500")));
    assert_eq!(dec(&r_sep["net_pay"]) - dec(&a_sep["net_pay"]), n("900"), "same pay otherwise");

    // 11. Paid once, it can only be ended.
    refused(t.k.cancel(&p.hr, "BenefitEnrolment", uid(&en), None).await, "end the enrolment instead");

    // 3. Ravi enrolled from 15 September after September was paid: from the first day not yet paid.
    let r_en = t.ins_submit(&p.hr, "BenefitEnrolment", json!({"employee": ravi["id"], "plan": health["id"], "coverage_from": "2026-09-15"})).await;
    let r_en = t.get("BenefitEnrolment", uid(&r_en)).await;
    let r_made = mine(&ravi, &r_en["number"]).await;
    assert_eq!(r_made.len(), 2);
    assert!(r_made.iter().all(|a| a["payroll_date"] == json!("2026-10-01")), "{r_made:?}");

    // 9. Neither of them may end or cancel; 10. ended before any slip took it, both records are cancelled.
    forbidden(t.k.run_action(&him, "BenefitEnrolment", uid(&r_en), "end", json!({})).await);
    forbidden(t.k.cancel(&him, "BenefitEnrolment", uid(&r_en), None).await);
    let ended = t.act(&p.pm, "BenefitEnrolment", uid(&r_en), "end", json!({})).await;
    assert_eq!(ended["status"], json!("Ended"));
    assert!(mine(&ravi, &r_en["number"]).await.iter().all(|a| a["docstatus"] == json!(2)), "never paid: cancelled");
    assert!(t.k.run_action(&p.pm, "BenefitEnrolment", uid(&r_en), "end", json!({})).await.is_err(), "ended once");

    // 10. Asha's, paid for September, ends with September; October's slip has none of it.
    t.act(&p.pm, "BenefitEnrolment", uid(&en), "end", json!({})).await;
    for a in mine(&asha, &en["number"]).await {
        assert_eq!((a["docstatus"].clone(), a["to_date"].clone()), (json!(1), json!("2026-09-30")), "ends with the last period paid");
    }
    p.run("2026-10-01", "2026-10-31", true).await;
    let a_oct = p.slip(&asha, "2026-10-01").await;
    assert_eq!((amount_of(&a_oct, "deductions", "HP"), amount_of(&a_oct, "employer_contributions", "HPE")), (Decimal::ZERO, Decimal::ZERO));
    // 5. Ended, she may enrol in the same plan again.
    let again = t.ins(&p.hr, "BenefitEnrolment", json!({"employee": asha["id"], "plan": health["id"]})).await;
    t.k.delete(&p.hr, "BenefitEnrolment", uid(&again), None).await.expect("a draft goes");

    // 11. Submitted and cancelled before any slip took it: both records cancelled.
    let r2 = t.ins_submit(&p.hr, "BenefitEnrolment", json!({"employee": ravi["id"], "plan": health["id"]})).await;
    let r2 = t.get("BenefitEnrolment", uid(&r2)).await;
    assert_eq!(mine(&ravi, &r2["number"]).await.len(), 2);
    t.k.cancel(&p.hr, "BenefitEnrolment", uid(&r2), None).await.expect("cancelled before any slip");
    assert_eq!(t.get("BenefitEnrolment", uid(&r2)).await["status"], json!("Cancelled"));
    assert!(mine(&ravi, &r2["number"]).await.iter().all(|a| a["docstatus"] == json!(2)));

    // 4. Two submits of one draft at once make one deduction.
    let draft = t.ins(&p.hr, "BenefitEnrolment", json!({"employee": ravi["id"], "plan": life["id"]})).await;
    let (x, y) = tokio::join!(t.k.submit(&p.hr, "BenefitEnrolment", uid(&draft), None), t.k.submit(&p.hr, "BenefitEnrolment", uid(&draft), None));
    assert!(x.is_ok() != y.is_ok(), "one submit: {x:?} {y:?}");
    let draft = t.get("BenefitEnrolment", uid(&draft)).await;
    assert_eq!(mine(&ravi, &draft["number"]).await.len(), 1, "the deduction once; the employer gives nothing here");

    // 6 to 8. Enrolling oneself: only in the window or as a new joiner, only when eligible, only oneself.
    let window = |name: &str, opens: i64, closes: i64, extra: Value| {
        let mut v = obj(json!({"coverage_from": days_from(t, -30).to_string(), "coverage_to": days_from(t, 300).to_string(),
                               "enrolment_opens": days_from(t, opens).to_string(), "enrolment_closes": days_from(t, closes).to_string(), "new_joiner_days": 30}));
        v.extend(obj(extra));
        plan(name, Value::Object(v))
    };
    let later = t.ins(&p.hr, "BenefitPlan", window("Later", 5, 10, json!({}))).await;
    let past = t.ins(&p.hr, "BenefitPlan", window("Past", -10, -1, json!({}))).await;
    let open = t.ins(&p.hr, "BenefitPlan", window("Open", -1, 5, json!({}))).await;
    let contract = t.one("EmploymentType", json!({"employment_type_name": "Contract"})).await;
    let contractors = t.ins(&p.hr, "BenefitPlan", window("Contractors", -1, 5, json!({"eligible_types": [{"employment_type": contract["id"]}]}))).await;
    let waits = t.ins(&p.hr, "BenefitPlan", window("Waits", -1, 5, json!({"waiting_period_days": 30}))).await;
    let draft_for = |who: &Ctx, e: &Doc, plan: &Doc| {
        let v = json!({"employee": e["id"], "plan": plan["id"]});
        let (t, who) = (t, who.clone());
        async move { t.ins(&who, "BenefitEnrolment", v).await }
    };
    refused(
        t.try_ins(&me, "BenefitEnrolment", json!({"employee": asha["id"], "plan": open["id"], "coverage_from": days_from(t, -1).to_string()})).await,
        "cannot be before today",
    );
    for (pl, why) in [(&later, "closed"), (&past, "closed"), (&contractors, "not for your employment type")] {
        let d = draft_for(&me, &asha, pl).await;
        assert_eq!(d["coverage_from"], json!(t.admin.today().to_string()), "from today");
        refused(t.k.submit(&me, "BenefitEnrolment", uid(&d), None).await, why);
        if pl["id"] == later["id"] {
            t.submit(&p.hr, "BenefitEnrolment", uid(&d)).await;
        }
    }
    let ok = draft_for(&me, &asha, &open).await;
    t.submit(&me, "BenefitEnrolment", uid(&ok)).await;
    let nia = t.employee("Nia", json!({"user": "nia@hrben.test", "date_of_joining": days_from(t, -5).to_string()})).await;
    let d = draft_for(&nia_u, &nia, &past).await;
    t.submit(&nia_u, "BenefitEnrolment", uid(&d)).await;
    let d = draft_for(&nia_u, &nia, &waits).await;
    refused(t.k.submit(&nia_u, "BenefitEnrolment", uid(&d), None).await, &format!("you can enrol from {}", days_from(t, 25)));
    forbidden(t.try_ins(&me, "BenefitEnrolment", json!({"employee": ravi["id"], "plan": open["id"]})).await);
    assert!(t.k.get(&him, "BenefitEnrolment", uid(&ok), false).await.is_err(), "Ravi does not read Asha's");
    assert_eq!(t.list(&him, "BenefitEnrolment", json!({})).await.len(), 3, "his own three");

    // 13. Erased with her, her dependants go and the amounts stay.
    t.k.erase_personal_data(&t.admin, "asha@hrben.test", "erasure request").await.expect("erased");
    let gone = t.get("BenefitEnrolment", uid(&en)).await;
    assert_eq!((gone["dependants"].clone(), dec(&gone["employee_contribution"])), (json!([]), n("900")));
}

/// hr-10: overtime under a rule that pays: one additional salary per approved request, hours x multiplier x (the
/// assignment's base / the rule's hours in a pay period) at the currency's precision, in the first period not yet paid;
/// taken back by cancelling the request until a slip paid it.
async fn overtime_pay_scenario() {
    let p = P::new("hrotp").await;
    let t = &p.t;
    let maya = t.user("maya@hrotp.test", &["Employee", "Leave Approver"]).await;
    let me = t.user("asha@hrotp.test", &["Employee"]).await;
    let him = t.user("ravi@hrotp.test", &["Employee"]).await;
    let day = t.ins(&t.admin, "ShiftType", json!({"shift_name": "Day", "start_time": "09:00", "end_time": "17:00"})).await;
    let boss = t.employee("Maya", json!({"user": "maya@hrotp.test"})).await;
    let asha = p.hire("Asha", "100000").await;
    t.k.update(&t.admin, "Employee", uid(&asha), obj(json!({"user": "asha@hrotp.test", "reports_to": boss["id"], "default_shift": day["id"]})), None)
        .await
        .expect("Asha");
    let ravi = t.employee("Ravi", json!({"user": "ravi@hrotp.test", "reports_to": boss["id"], "default_shift": day["id"]})).await;
    let ot = t
        .ins(
            &p.pm,
            "SalaryComponent",
            json!({"component_name": "Overtime", "abbr": "OT", "component_type": "Earning", "depends_on_payment_days": false, "is_tax_applicable": true}),
        )
        .await;
    let ded = t.one("SalaryComponent", json!({"abbr": "PF"})).await;
    let rule = |extra: Value| {
        let mut v = obj(json!({"rule_name": "Paid overtime", "company": t.c(), "day_kind": "Working Day", "compensation": "Pay", "multiplier": "1.5",
                               "pay_salary_component": ot["id"], "pay_hours_per_period": "208"}));
        v.extend(obj(extra));
        Value::Object(v)
    };
    refused(t.try_ins(&t.admin, "OvertimeRule", rule(json!({"pay_salary_component": ded["id"]}))).await, "component_type must be \"Earning\"");
    refused(t.try_ins(&t.admin, "OvertimeRule", rule(json!({"compensation": "Time Off"}))).await, "leave_type");
    t.ins(&t.admin, "OvertimeRule", rule(json!({}))).await;
    let worked = |e: &Doc, on: &str| {
        let v = json!({"employee": e["id"], "attendance_date": on, "status": "Present", "shift": day["id"], "working_hours": "11"});
        async move { t.ins_submit(&t.admin, "Attendance", v).await }
    };
    let ask = |who: &Ctx, e: &Doc, on: &str, hours: &str| {
        let (who, v) = (who.clone(), json!({"employee": e["id"], "work_date": on, "hours": hours}));
        async move { t.ins(&who, "OvertimeRequest", v).await }
    };
    let paid_by = |r: &Doc| {
        let number = r["number"].clone();
        let e = r["employee"].clone();
        async move {
            let mut out = Vec::new();
            for a in t.list(&t.admin, "AdditionalSalary", json!({"employee": e})).await {
                let a = t.get("AdditionalSalary", uid(&a)).await;
                if a["ref_docname"] == number {
                    out.push(a);
                }
            }
            out
        }
    };
    for on in ["2026-09-14", "2026-09-15", "2026-09-16"] {
        worked(&asha, on).await;
    }
    worked(&ravi, "2026-09-14").await;

    // Approved: 2 h x 1.5 x 100,000 / 208 = 1,442.3077 is paid as 1,442.31 with September, once.
    let r1 = ask(&me, &asha, "2026-09-14", "2").await;
    t.trans(&maya, "OvertimeRequest", uid(&r1), "Approve").await.expect("approve");
    let r1 = t.get("OvertimeRequest", uid(&r1)).await;
    assert_eq!((r1["status"].clone(), dec(&r1["pay_amount"]), r1["days_credited"].clone()), (json!("Approved"), n("1442.31"), Value::Null));
    let a1 = paid_by(&r1).await;
    assert_eq!(a1.len(), 1);
    assert_eq!(
        (a1[0]["id"].clone(), a1[0]["salary_component"].clone(), dec(&a1[0]["amount"]), a1[0]["payroll_date"].clone(), a1[0]["docstatus"].clone()),
        (r1["pay_additional_salary"].clone(), ot["id"].clone(), n("1442.31"), json!("2026-09-14"), json!(1))
    );
    assert_eq!(a1[0]["recurring"], json!(false));

    // Two approvals at once pay once.
    let r2 = ask(&me, &asha, "2026-09-15", "1").await;
    let (x, y) = tokio::join!(t.trans(&maya, "OvertimeRequest", uid(&r2), "Approve"), t.trans(&maya, "OvertimeRequest", uid(&r2), "Approve"));
    assert!(x.is_ok() != y.is_ok(), "one approval: {x:?} {y:?}");
    let r2 = t.get("OvertimeRequest", uid(&r2)).await;
    assert_eq!((paid_by(&r2).await.len(), dec(&r2["pay_amount"])), (1, n("721.15")));

    // No assignment on the day: nothing is approved.
    let rr = ask(&him, &ravi, "2026-09-14", "1").await;
    refused(t.trans(&maya, "OvertimeRequest", uid(&rr), "Approve").await, "no salary structure assignment");
    assert_eq!(t.get("OvertimeRequest", uid(&rr)).await["status"], json!("Open"));

    // September's slip pays both; once paid, the request cannot be cancelled.
    p.run("2026-09-01", "2026-09-30", true).await;
    assert_eq!(amount_of(&p.slip(&asha, "2026-09-01").await, "earnings", "OT"), n("2163.46"));
    refused(t.trans(&maya, "OvertimeRequest", uid(&r1), "Cancel").await, "already paid");
    assert_eq!(t.get("OvertimeRequest", uid(&r1)).await["status"], json!("Approved"));

    // Asked after September was paid: paid from the first day not yet paid; cancelled before October's slip, taken back.
    let r3 = ask(&me, &asha, "2026-09-16", "1").await;
    t.trans(&maya, "OvertimeRequest", uid(&r3), "Approve").await.expect("approve");
    let r3 = t.get("OvertimeRequest", uid(&r3)).await;
    assert_eq!(paid_by(&r3).await[0]["payroll_date"], json!("2026-10-01"));
    t.trans(&maya, "OvertimeRequest", uid(&r3), "Cancel").await.expect("cancel before it is paid");
    let r3 = t.get("OvertimeRequest", uid(&r3)).await;
    assert_eq!((r3["status"].clone(), paid_by(&r3).await[0]["docstatus"].clone()), (json!("Cancelled"), json!(2)));
    p.run("2026-10-01", "2026-10-31", true).await;
    assert_eq!(amount_of(&p.slip(&asha, "2026-10-01").await, "earnings", "OT"), Decimal::ZERO, "taken back");
}

fn loan_row(s: &Doc) -> Option<(Decimal, Decimal, String)> {
    s["loans"].as_array().unwrap().first().map(|r| (dec(&r["principal"]), dec(&r["interest"]), r["note"].as_str().unwrap_or("").to_string()))
}

/// Loans: one over six months at 12% a year with a month deferred, its slip corrected and its run
/// cancelled, a lump sum and an early payoff; one whose instalment is more than a low month's pay,
/// written off; and a leaver's, closed by the full and final statement. The loan account holds
/// what the loans say is owed at every step.
async fn loans_scenario() {
    let p = P::new("hrloan").await;
    let t = &p.t;
    let (asha, ben, chen) = (p.hire("Asha", "100000").await, p.hire("Ben", "10000").await, p.hire("Chen", "50000").await);
    let lend = |e: &Doc, amount: &str, terms: Value| {
        let mut v =
            obj(json!({"employee": e["id"], "loan_amount": amount, "posting_date": "2026-08-25", "repayment_start_date": "2026-09-01", "purpose": "Housing"}));
        v.extend(obj(terms));
        let p = &p;
        async move { p.t.ins_submit(&p.pm, "EmployeeLoan", Value::Object(v)).await }
    };
    let agree = || async {
        let loans = t.list(&t.admin, "EmployeeLoan", json!({"docstatus": 1})).await;
        let owed: Decimal = loans.iter().map(|l| dec(&l["balance"])).sum();
        assert_eq!(t.gl("Employee Loans").await, owed, "the loan account holds what the loans say is owed");
        owed
    };
    let loan = |l: &Doc| t.get("EmployeeLoan", uid(l));
    let bank = t.gl("Primary Bank").await;
    let a_loan = lend(&asha, "60000", json!({"interest_rate": "12", "repayment_method": "Number of Periods", "repayment_periods": 6})).await;
    let b_loan = lend(&ben, "30000", json!({"repayment_method": "Amount per Period", "repayment_amount": "15000"})).await;
    let c_loan = lend(&chen, "20000", json!({"repayment_periods": 6})).await;
    assert_eq!((agree().await, t.gl("Primary Bank").await - bank), (n("110000"), n("-110000")), "paid from the bank");
    let a = loan(&a_loan).await;
    assert_eq!((a["status"].clone(), a["schedule"].as_array().unwrap().len()), (json!("Repaying"), 6), "{a:?}");
    refused(
        t.try_ins(
            &p.pm,
            "EmployeeLoan",
            json!({"employee": ben["id"], "loan_amount": "50000", "posting_date": "2026-08-25", "repayment_start_date": "2026-09-01", "interest_rate": "24",
            "repayment_method": "Amount per Period", "repayment_amount": "500"}),
        )
        .await,
        "does not cover the first month's interest (1000)",
    );

    // ───────────── September: equal instalments, interest first; Ben's pay too low ─────────────
    p.run("2026-09-01", "2026-09-30", true).await;
    let s_asha = p.slip(&asha, "2026-09-01").await;
    assert_eq!(loan_row(&s_asha).map(|r| (r.0, r.1)), Some((n("9752.90"), n("600"))), "10,352.90: a month's interest on 60,000 and the rest");
    assert_eq!(dec(&s_asha["total_loan_repayment"]), n("10352.90"));
    assert_eq!(dec(&s_asha["gross_pay"]) - dec(&s_asha["total_deduction"]), dec(&s_asha["net_pay"]));
    assert_eq!(t.gl("Interest on Employee Loans").await, n("-600"));
    let s_ben = p.slip(&ben, "2026-09-01").await;
    let (taken, _, note) = loan_row(&s_ben).unwrap();
    assert_eq!((taken, dec(&s_ben["net_pay"])), (n("10000"), Decimal::ZERO), "never more than the pay allows");
    assert!(note.contains("10000 of the 15000 due"), "{note}");
    agree().await;

    // ───────────── October deferred for Asha; Ben's shortfall comes with his next instalment ─────────────
    refused(t.k.run_action(&p.pm, "EmployeeLoan", uid(&a_loan), "defer_instalment", json!({"period": "2026-10-10"})).await, "say why");
    refused(
        t.k.run_action(&p.pm, "EmployeeLoan", uid(&a_loan), "defer_instalment", json!({"period": "2026-09-10", "reason": "Wedding"})).await,
        "already deducted the instalment of 2026-09-01",
    );
    t.act(&p.pm, "EmployeeLoan", uid(&a_loan), "defer_instalment", json!({"period": "2026-10-10", "reason": "Wedding in the family"})).await;
    p.run("2026-10-01", "2026-10-31", true).await;
    assert!(loan_row(&p.slip(&asha, "2026-10-01").await).is_none(), "deferred");
    let o_ben = p.slip(&ben, "2026-10-01").await;
    assert_eq!(loan_row(&o_ben).map(|r| r.0), Some(n("10000")), "20,000 due, as much as the pay allows");
    agree().await;
    // What is left of Ben's is written off.
    refused(t.k.run_action(&p.pm, "EmployeeLoan", uid(&b_loan), "write_off", json!({"reason": "Hardship"})).await, "account");
    let bad = t.ins(&t.admin, "Account", json!({"account_name": "Loans Written Off", "company": t.c(), "root_type": "Expense"})).await;
    t.act(&p.pm, "EmployeeLoan", uid(&b_loan), "write_off", json!({"account": bad["id"], "reason": "Hardship"})).await;
    let b = loan(&b_loan).await;
    assert_eq!((b["status"].clone(), dec(&b["balance"]), t.gl("Loans Written Off").await), (json!("Written Off"), Decimal::ZERO, n("10000")));
    refused(t.k.cancel(&p.pm, "EmployeeLoan", uid(&b_loan), None).await, "repaid in part");
    agree().await;

    // ───────────── November: corrected, then its run cancelled and made again ─────────────
    let nov = p.run("2026-11-01", "2026-11-30", true).await;
    let n_asha = p.slip(&asha, "2026-11-01").await;
    let (principal, interest, _) = loan_row(&n_asha).unwrap();
    assert_eq!(interest, n("502.47"), "on the 50,247.10 left");
    let after_nov = agree().await;
    let fixed = p.correct(&n_asha).await;
    assert_eq!(loan_row(&fixed).map(|r| (r.0, r.1)), Some((principal, interest)), "given back and taken again, once");
    assert_eq!(agree().await, after_nov);
    t.k.cancel(&p.pm, "PayrollEntry", nov, None).await.expect("cancel November");
    assert_eq!(dec(&loan(&a_loan).await["balance"]), n("50247.10"), "November's instalment given back");
    agree().await;
    p.run("2026-11-01", "2026-11-30", true).await;
    assert_eq!(loan_row(&p.slip(&asha, "2026-11-01").await).map(|r| r.0), Some(principal));
    agree().await;

    // ───────────── a lump sum, then paid off early ─────────────
    let before = dec(&loan(&a_loan).await["balance"]);
    refused(t.k.run_action(&p.pm, "EmployeeLoan", uid(&a_loan), "repay", json!({"amount": "99999999"})).await, "left to repay");
    t.act(&p.pm, "EmployeeLoan", uid(&a_loan), "repay", json!({"amount": "20000", "posting_date": "2026-12-05"})).await;
    assert_eq!(dec(&loan(&a_loan).await["balance"]), before - n("20000"));
    agree().await;
    // Chen leaves on 15 December: his statement's own slip takes December's instalment, the statement the rest.
    let sep = t
        .ins_submit(
            &p.hr,
            "EmployeeSeparation",
            json!({"employee": chen["id"], "reason": "Resignation", "resignation_letter_date": "2026-11-15",
            "relieving_date": "2026-12-15", "shortfall_settlement": "Waive"}),
        )
        .await;
    let fnf = t.act(&p.hr, "EmployeeSeparation", uid(&sep), "make_full_and_final", json!({})).await;
    let fnf = t.get("FullAndFinalStatement", vid(&fnf)).await;
    let last_pay = fnf["payables"].as_array().unwrap().iter().find(|r| r["reference_type"] == json!("Salary Slip")).unwrap().clone();
    let own = t.get("SalarySlip", last_pay["reference"].as_str().unwrap().parse().unwrap()).await;
    let in_last_pay = loan_row(&own).unwrap().0;
    let owed = fnf["receivables"].as_array().unwrap().iter().find(|r| r["reference_type"] == json!("Employee Loan")).unwrap().clone();
    assert_eq!(dec(&owed["amount"]) + in_last_pay, dec(&loan(&c_loan).await["balance"]), "{fnf:?}");
    t.submit(&p.hr, "FullAndFinalStatement", uid(&fnf)).await;
    let je = t.act(&p.hr, "FullAndFinalStatement", uid(&fnf), "make_payment_entry", json!({})).await;
    t.submit(&p.acct, "JournalEntry", vid(&je)).await;
    let c = loan(&c_loan).await;
    assert_eq!((c["status"].clone(), dec(&c["balance"])), (json!("Repaid"), Decimal::ZERO), "closed by the statement");
    agree().await;

    p.run("2026-12-01", "2026-12-31", true).await;
    let d_asha = p.slip(&asha, "2026-12-01").await;
    assert!(loan_row(&d_asha).unwrap().0 < principal, "the rest spread over the months left");
    agree().await;
    let payoff = t.act(&p.pm, "EmployeeLoan", uid(&a_loan), "repay", json!({"posting_date": "2027-01-05"})).await;
    assert!(payoff["message"].as_str().unwrap().contains("paid off"));
    let a = loan(&a_loan).await;
    assert_eq!((a["status"].clone(), dec(&a["balance"])), (json!("Repaid"), Decimal::ZERO));
    assert_eq!(agree().await, Decimal::ZERO);
    p.run("2027-01-01", "2027-01-31", true).await;
    assert!(loan_row(&p.slip(&asha, "2027-01-01").await).is_none());
    refused(t.k.run_action(&p.pm, "EmployeeLoan", uid(&a_loan), "repay", json!({})).await, "not available");
}

/// Leave and attendance changed after the payroll ran: leave without pay approved late, refused until
/// the slip says how, then carried to the next pay at September's day's pay; the same left for a
/// correction instead; the period carried from corrected afterwards, with nothing carried twice; an
/// absence removed (a refund); paid leave swapped for paid leave going through.
async fn late_changes_scenario() {
    let p = P::new("hrlate").await;
    let t = &p.t;
    let approver = t.user("la@hrlate.test", &["Leave Approver"]).await;
    let (asha, ben) = (p.hire("Asha", "30000").await, p.hire("Ben", "30000").await);
    let lt = |name: &'static str| async move { t.one("LeaveType", json!({"leave_type_name": name})).await["id"].as_str().unwrap().to_string() };
    let (casual, sick, lwp) = (lt("Casual Leave").await, lt("Sick Leave").await, lt("Leave Without Pay").await);
    for e in [&asha, &ben] {
        for kind in [&casual, &sick] {
            t.ins_submit(
                &p.hr,
                "LeaveAllocation",
                json!({"employee": e["id"], "leave_type": kind, "from_date": "2026-01-01", "to_date": "2026-12-31", "new_leaves_allocated": "5"}),
            )
            .await;
        }
    }
    let leave = |e: &Doc, kind: &str, day: &str| {
        let v = json!({"employee": e["id"], "leave_type": kind, "from_date": day, "to_date": day, "reason": "family"});
        let hr = &p.hr;
        async move { t.ins(hr, "LeaveApplication", v).await }
    };
    let approve = |a: &Doc| t.trans(&p.hr, "LeaveApplication", uid(a), "Approve");
    let choose = |s: &Doc, how: &str| t.k.run_action(&p.pm, "SalarySlip", uid(s), "choose_late_changes", json!({"handling": how}));
    let ledger_of = |a: &Doc| {
        let a = a["id"].as_str().unwrap().to_string();
        async move { t.list(&t.admin, "LeaveLedgerEntry", json!({"transaction_id": a})).await.len() }
    };

    p.run("2026-09-01", "2026-09-30", true).await;
    let s_asha = p.slip(&asha, "2026-09-01").await;
    assert_eq!(dec(&s_asha["payment_days"]), n("30"));

    // ───────────── leave without pay approved for a September day: refused until the slip says how ─────────────
    let a_lwp = leave(&asha, &lwp, "2026-09-14").await;
    refused(approve(&a_lwp).await, "is already submitted (salary slip");
    assert_eq!((t.get("LeaveApplication", uid(&a_lwp)).await["docstatus"].clone(), ledger_of(&a_lwp).await), (json!(0), 0), "nothing went through");
    forbidden(t.k.run_action(&approver, "SalarySlip", uid(&s_asha), "choose_late_changes", json!({"handling": "Carry to Next Pay"})).await);
    choose(&s_asha, "Carry to Next Pay").await.expect("carry");
    approve(&a_lwp).await.expect("approved once the slip says how");
    assert_eq!(ledger_of(&a_lwp).await, 1, "the leave ledger has it");
    let s_asha = t.get("SalarySlip", uid(&s_asha)).await;
    assert_eq!(
        (s_asha["changed_after_payroll"].clone(), dec(&s_asha["pending_adjustment_days"]), dec(&s_asha["pending_adjustment"])),
        (json!(true), n("-1"), n("-1000"))
    );
    // Ben's for a correction instead; his paid leave swapped for another paid leave goes through as it is.
    let s_ben = p.slip(&ben, "2026-09-01").await;
    let cas = leave(&ben, &casual, "2026-09-16").await;
    approve(&cas).await.expect("paid leave on a paid day changes nothing paid");
    t.trans(&p.hr, "LeaveApplication", uid(&cas), "Cancel").await.expect("cancel the casual leave");
    approve(&leave(&ben, &sick, "2026-09-16").await).await.expect("sick leave in its place");
    assert_eq!(t.get("SalarySlip", uid(&s_ben)).await["changed_after_payroll"], json!(false));
    choose(&s_ben, "Correct the Slip").await.expect("correct");
    approve(&leave(&ben, &lwp, "2026-09-21").await).await.expect("left for a correction");

    // ───────────── October carries Asha's day, at September's day's pay; Ben's waits ─────────────
    // An absence of Asha's in October, marked before its run.
    let absent = t.ins_submit(&p.hr, "Attendance", json!({"employee": asha["id"], "attendance_date": "2026-10-20", "status": "Absent"})).await;
    let salaries = t.gl("Salaries").await;
    p.run("2026-10-01", "2026-10-31", true).await;
    let o_asha = p.slip(&asha, "2026-10-01").await;
    let rows = o_asha["adjustments"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0]["period_start"].clone(), dec(&rows[0]["days"]), dec(&rows[0]["daily_rate"]), dec(&rows[0]["amount"]), rows[0]["salary_slip"].clone()),
        (json!("2026-09-01"), n("-1"), n("1000"), n("-1000"), s_asha["id"].clone())
    );
    assert!(rows[0]["reason"].as_str().unwrap().contains("0 unpaid days when salary slip"), "{}", rows[0]["reason"]);
    let o_flat = amount_of(&o_asha, "earnings", "FLAT");
    assert_eq!((dec(&o_asha["payment_days"]), dec(&o_asha["gross_pay"])), (n("30"), o_flat - n("1000")));
    assert!(p.slip(&ben, "2026-10-01").await["adjustments"].as_array().unwrap().is_empty(), "left for a correction");
    assert_eq!(t.gl("Salaries").await - salaries, dec(&o_asha["gross_pay"]) + dec(&p.slip(&ben, "2026-10-01").await["gross_pay"]), "posted with the run");
    assert_eq!(t.get("SalarySlip", uid(&s_asha)).await["changed_after_payroll"], json!(false), "carried once");
    assert_eq!(dec(&t.get("SalarySlip", uid(&s_ben)).await["pending_adjustment_days"]), n("-1"));

    // ───────────── corrections: Ben's as chosen; Asha's after its day was carried ─────────────
    let fixed_ben = p.correct(&s_ben).await;
    assert_eq!((dec(&fixed_ben["payment_days"]), dec(&fixed_ben["adjustment_amount"])), (n("29"), Decimal::ZERO));
    let fixed_asha = p.correct(&s_asha).await;
    assert_eq!(
        (dec(&fixed_asha["payment_days"]), dec(&fixed_asha["adjustment_amount"]), dec(&fixed_asha["gross_pay"])),
        (n("29"), n("1000"), dec(&s_asha["gross_pay"])),
        "it pays the day as it is now and takes back what October carried"
    );

    // ───────────── the October absence removed after its run: a refund at October's day's pay ─────────────
    refused(t.k.cancel(&p.hr, "Attendance", uid(&absent), None).await, "Changes After Payroll");
    choose(&o_asha, "Carry to Next Pay").await.expect("carry");
    t.k.cancel(&p.hr, "Attendance", uid(&absent), None).await.expect("absence removed");
    p.run("2026-11-01", "2026-11-30", true).await;
    let n_asha = p.slip(&asha, "2026-11-01").await;
    let rows = n_asha["adjustments"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "October's refund only: September is not carried twice");
    assert_eq!((rows[0]["period_start"].clone(), dec(&rows[0]["days"]), dec(&rows[0]["amount"])), (json!("2026-10-01"), n("1"), n("967.74")));
    assert!(p.slip(&ben, "2026-11-01").await["adjustments"].as_array().unwrap().is_empty());
    for s in t.list(&t.admin, "SalarySlip", json!({"docstatus": 1})).await {
        assert_eq!(s["changed_after_payroll"], json!(false), "nothing waits: {}", s["number"]);
    }
}

/// A salary slip prints as a payslip: its figures and labels, Draft until submitted, and a name
/// with markup escaped. Set `PRINT_SAMPLES_DIR` to keep the rendered pages.
async fn payslip_print_scenario() {
    let t = T::new("hrslip").await;
    let pm = t.user("pm@hrslip.test", &["Payroll Manager"]).await;
    let account = |name: &str| json!({"account_name": name, "company": t.c(), "root_type": "Liability"});
    let owed = t.ins(&t.admin, "Account", account("Employer PF Payable")).await;
    let (bs, hra, pf) = (
        t.one("SalaryComponent", json!({"abbr": "BS"})).await,
        t.one("SalaryComponent", json!({"abbr": "HRA"})).await,
        t.one("SalaryComponent", json!({"abbr": "PF"})).await,
    );
    let pf_acc = t.ins(&t.admin, "Account", account("Provident Fund Payable")).await;
    t.k.update(&pm, "SalaryComponent", uid(&pf), obj(json!({"accounts": [{"company": t.c(), "account": pf_acc["id"]}]})), None).await.unwrap();
    let epf = t
        .ins(
            &pm,
            "SalaryComponent",
            json!({"component_name": "Employer Provident Fund", "abbr": "EPF", "component_type": "Employer Contribution", "amount_based_on_formula": true,
                   "formula": "min(BS * payment_days / working_days, 15000) * 0.12", "depends_on_payment_days": false,
                   "accounts": [{"company": t.c(), "account": owed["id"]}]}),
        )
        .await;
    let line = |c: &Doc| json!({"salary_component": c["id"]});
    let st = t
        .ins_submit(
            &pm,
            "SalaryStructure",
            json!({"structure_name": "Payslip", "company": t.c(), "payroll_frequency": "Monthly", "earnings": [line(&bs), line(&hra)],
                   "deductions": [line(&pf)], "employer_contributions": [line(&epf)]}),
        )
        .await;
    let priya = t.employee("Priya", json!({"bank_name": "Test Bank", "bank_account_no": "0011223344", "tax_id": "ABCDE1234F"})).await;
    let evil = t.employee("<script>alert(1)</script>", json!({})).await;
    for e in [&priya, &evil] {
        t.ins_submit(&pm, "SalaryStructureAssignment", json!({"employee": e["id"], "salary_structure": st["id"], "from_date": "2026-04-01", "base": "100000"}))
            .await;
    }
    let pe = t.ins(&pm, "PayrollEntry", json!({"company": t.c(), "posting_date": "2026-09-30", "start_date": "2026-09-01", "end_date": "2026-09-30"})).await;
    let pe_id = vid(&t.act(&pm, "PayrollEntry", uid(&pe), "get_employees", json!({})).await);
    t.submit(&pm, "PayrollEntry", pe_id).await;
    t.act(&pm, "PayrollEntry", pe_id, "create_salary_slips", json!({})).await;
    let slip_of = |e: &Doc| {
        let t = &t;
        let e = e["id"].as_str().unwrap().to_string();
        async move { t.one("SalarySlip", json!({"employee": e})).await }
    };
    let (s1, s2) = (slip_of(&priya).await, slip_of(&evil).await);
    let keep = |name: &str, html: &str| {
        if let Ok(dir) = std::env::var("PRINT_SAMPLES_DIR") {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(std::path::Path::new(&dir).join(format!("{name}.html")), html).unwrap();
        }
    };
    let has = |html: &str, parts: &[&str]| {
        for p in parts {
            assert!(html.contains(p), "{p} in {html}");
        }
    };

    // A draft says so, and prints the employee's name escaped.
    let draft = t.k.render_print(&pm, "SalarySlip", uid(&s2)).await.unwrap();
    has(&draft, &["Draft", "&lt;script&gt;alert(1)&lt;&#x2f;script&gt;"]);
    assert!(!draft.contains("<script>alert"), "markup in a name is escaped");

    t.act(&pm, "PayrollEntry", pe_id, "submit_salary_slips", json!({})).await;
    let page = t.k.render_print(&pm, "SalarySlip", uid(&s1)).await.unwrap();
    keep("payslip", &page);
    has(
        &page,
        &[
            "Payslip",
            "2026-09-01",
            "2026-09-30",
            "Priya Test",
            "Test Bank",
            "Earnings",
            "Deductions",
            "Gross pay",
            "Total deductions",
            "Net pay",
            "Employer contributions",
            "not part of your pay",
            "Provident Fund",
            "Working days",
            "Paid days",
        ],
    );
    assert!(!page.contains("Draft") && !page.contains("Cancelled"), "a submitted slip is neither");
    for empty in ["Off-cycle", "Final settlement", "Salary held", "Arrears of earlier", "<dd></dd>", "<h2></h2>"] {
        assert!(!page.contains(empty), "{empty} does not print when it does not apply");
    }
    let s1 = t.get("SalarySlip", uid(&s1)).await;
    for f in ["gross_pay", "total_deduction", "net_pay", "total_employer_contribution"] {
        let shown = ferrum_kernel::print::format_money(&s1[f], 2);
        assert!(page.contains(&shown), "{f} {shown} in {page}");
    }
}

// ───────────────────────────── employee documents ─────────────────────────────

/// Sends of a template in the workspace.
async fn sends(t: &T, template: &str) -> i64 {
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query_scalar("select count(*) from message_send where tenant_id = $1 and template = $2")
        .bind(t.tenant)
        .bind(template)
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

/// Documents on employees: types say who uploads and sees them; HR verifies; the upkeep warns the employee and
/// HR once before expiry (also when two runs race); the report lists what expires and what is missing.
async fn documents_scenario() {
    let t = T::new("hrdocs").await;
    let hr = t.user("hr@hrdocs.test", &["HR Manager"]).await;
    let clerk = t.user("clerk@hrdocs.test", &["HR User"]).await;
    let asha_ctx = t.user("asha@hrdocs.test", &["Employee"]).await;
    let mira_ctx = t.user("mira@hrdocs.test", &["Employee"]).await;
    let ravi_ctx = t.user("ravi@hrdocs.test", &["Employee"]).await;
    let mira = t.employee("Mira", json!({"user": "mira@hrdocs.test"})).await;
    let asha = t.employee("Asha", json!({"user": "asha@hrdocs.test", "reports_to": mira["id"]})).await;
    let _ravi = t.employee("Ravi", json!({"user": "ravi@hrdocs.test"})).await;
    let kind = |name: &str, extra: Value| {
        let mut v = obj(json!({"type_name": name}));
        v.extend(obj(extra));
        Value::Object(v)
    };
    let permit = t
        .ins(
            &hr,
            "EmployeeDocumentType",
            kind("Work Permit", json!({"visible_to": "Employee and Manager", "expires": true, "warn_days_before": 30, "required": true})),
        )
        .await;
    let passport = t.ins(&hr, "EmployeeDocumentType", kind("Passport", json!({"category": "Identity", "self_upload": true, "expires": true}))).await;
    let bank = t.ins(&hr, "EmployeeDocumentType", kind("Bank Proof", json!({"category": "Bank", "visible_to": "HR only"}))).await;
    // The workspace's day (Asia/Kolkata, +05:30 all year), which is what HR stamps a warning with: UTC's date is the day
    // before for the first five and a half hours of each day there.
    let today = (chrono::Utc::now() + chrono::Duration::minutes(330)).date_naive();
    let in_10 = (today + chrono::Duration::days(10)).to_string();

    // The employee uploads their own passport; not a bank proof, not for a colleague, and an expiring type needs its date.
    let pass = t
        .ins(
            &asha_ctx,
            "EmployeeDocument",
            json!({"employee": asha["id"], "document_type": passport["id"], "document_number": "P1234567", "expiry_date": "2031-01-31"}),
        )
        .await;
    forbidden(t.try_ins(&asha_ctx, "EmployeeDocument", json!({"employee": asha["id"], "document_type": bank["id"]})).await);
    forbidden(t.try_ins(&asha_ctx, "EmployeeDocument", json!({"employee": mira["id"], "document_type": passport["id"], "expiry_date": "2031-01-31"})).await);
    refused(t.try_ins(&hr, "EmployeeDocument", json!({"employee": asha["id"], "document_type": permit["id"]})).await, "expiry_date");
    let work =
        t.ins(&hr, "EmployeeDocument", json!({"employee": asha["id"], "document_type": permit["id"], "document_number": "WP-1", "expiry_date": in_10})).await;
    let proof = t.ins(&hr, "EmployeeDocument", json!({"employee": asha["id"], "document_type": bank["id"]})).await;
    assert_eq!(work["category"], json!("General"));

    // Who sees what: the employee their own (not the HR-only bank proof), their manager the general permit only,
    // a colleague nothing, an HR user no bank document.
    let seen = |docs: Vec<Doc>| {
        let mut v: Vec<String> = docs.iter().map(|d| d["id"].as_str().unwrap().to_string()).collect();
        v.sort();
        v
    };
    let ids = |docs: &[&Doc]| {
        let mut v: Vec<String> = docs.iter().map(|d| d["id"].as_str().unwrap().to_string()).collect();
        v.sort();
        v
    };
    assert_eq!(seen(t.list(&asha_ctx, "EmployeeDocument", json!({})).await), ids(&[&pass, &work]));
    assert_eq!(seen(t.list(&mira_ctx, "EmployeeDocument", json!({})).await), ids(&[&work]));
    assert!(t.list(&ravi_ctx, "EmployeeDocument", json!({})).await.is_empty());
    assert_eq!(seen(t.list(&clerk, "EmployeeDocument", json!({})).await), ids(&[&pass, &work]));
    assert_eq!(seen(t.list(&hr, "EmployeeDocument", json!({})).await), ids(&[&pass, &work, &proof]));
    assert!(matches!(t.k.get(&mira_ctx, "EmployeeDocument", uid(&proof), false).await, Err(Error::NotFound(_))));

    // HR verifies; the employee cannot, nor change it once verified; a changed number takes the verification away.
    forbidden(t.k.run_action(&asha_ctx, "EmployeeDocument", uid(&pass), "verify", json!({})).await);
    let v = t.act(&clerk, "EmployeeDocument", uid(&pass), "verify", json!({})).await;
    assert_eq!(v["verified_by"], json!("clerk@hrdocs.test"));
    forbidden(t.k.update(&asha_ctx, "EmployeeDocument", uid(&pass), obj(json!({"document_number": "P7654321"})), None).await);
    let changed = t.k.update(&hr, "EmployeeDocument", uid(&pass), obj(json!({"document_number": "P7654321"})), None).await.unwrap();
    assert!(changed["verified_on"].is_null() && changed["verified_by"].is_null());

    // The permit enters its 30-day window: one warning, to Asha and the HR manager, however many runs race.
    let (a, b) = tokio::join!(ferrum_app_hr::upkeep(&t.k, t.tenant), ferrum_app_hr::upkeep(&t.k, t.tenant));
    a.unwrap();
    b.unwrap();
    assert_eq!(sends(&t, "hr.document_expiring").await, 2, "Asha and the HR manager, once");
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.unwrap();
    assert_eq!(sends(&t, "hr.document_expiring").await, 2, "nothing twice");
    assert_eq!(t.get("EmployeeDocument", uid(&work)).await["expiry_warned_on"], json!(today.to_string()));
    // Renewed with a later date, it is warned about again when that one nears.
    let renewed =
        t.k.update(&hr, "EmployeeDocument", uid(&work), obj(json!({"expiry_date": (today + chrono::Duration::days(20)).to_string()})), None).await.unwrap();
    assert!(renewed["expiry_warned_on"].is_null());
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.unwrap();
    assert_eq!(sends(&t, "hr.document_expiring").await, 4);

    // The report: Asha's permit expiring, Mira's and Ravi's missing; the passport is years away.
    let r = t.report(&hr, "expiring_documents", &[("company", &t.c())]).await.unwrap();
    let rows: Vec<(String, String)> =
        r["rows"].as_array().unwrap().iter().map(|r| (r["employee_name"].as_str().unwrap().to_string(), r["state"].as_str().unwrap().to_string())).collect();
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(
        rows.contains(&("Asha Test".into(), "Expiring".into()))
            && rows.contains(&("Mira Test".into(), "Missing".into()))
            && rows.contains(&("Ravi Test".into(), "Missing".into()))
    );
    // Looking a long way ahead brings the passport; an employee sees only their own rows.
    let far = t.report(&hr, "expiring_documents", &[("company", &t.c()), ("days", "3650")]).await.unwrap();
    assert_eq!(far["rows"].as_array().unwrap().len(), 4);
    let mine = t.report(&ravi_ctx, "expiring_documents", &[("company", &t.c())]).await.unwrap();
    assert_eq!(mine["rows"].as_array().unwrap().len(), 1);
    assert_eq!(mine["rows"][0]["employee_name"], json!("Ravi Test"));
}

// ───────────────────────────── onboarding and offboarding templates ─────────────────────────────

fn task(t: &Doc, name: &str) -> Doc {
    t["activities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["activity_name"] == json!(name))
        .and_then(|a| a.as_object().cloned())
        .unwrap_or_else(|| panic!("no task {name}"))
}

/// The activities with one task changed (by name).
fn tick(t: &Doc, name: &str, change: Value) -> Value {
    let rows: Vec<Value> = t["activities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            let mut a = a.as_object().cloned().unwrap();
            if a["activity_name"] == json!(name) {
                a.extend(obj(change.clone()));
            }
            Value::Object(a)
        })
        .collect();
    json!({"activities": rows})
}

/// Checklist templates chosen by department through data, copied in by `copy_lines` with dates from the joining
/// or last working day, assignees from the employee's fields or roles, tasks that wait for a document or an
/// approval, completion by required tasks, a hire's onboarding made from the offer, and overdue reminders once.
async fn checklist_scenario() {
    let t = T::new("hrchk").await;
    let hr = t.user("hr@hrchk.test", &["HR Manager"]).await;
    let mira_ctx = t.user("mira@hrchk.test", &["Employee"]).await;
    let eng = t.ins(&hr, "Department", json!({"department_name": "Engineering", "company": t.c()})).await;
    let id_card = t.ins(&hr, "EmployeeDocumentType", json!({"type_name": "ID Card"})).await;
    let mira = t.employee("Mira", json!({"user": "mira@hrchk.test"})).await;
    let standard = json!([
        {"task": "Laptop", "assignee_role": "HR Manager", "due_days": -2},
        {"task": "Meet the team", "assignee_field": "reports_to", "due_days": 0},
        {"task": "Collect ID card", "assignee_role": "HR Manager", "due_days": 3, "document_type": id_card["id"]},
        {"task": "Sign policy", "assignee_field": "reports_to", "due_days": 1, "requires_approval": true},
        {"task": "Team lunch", "assignee_field": "reports_to", "due_days": 5, "required": false},
    ]);
    t.ins(&hr, "ChecklistTemplate", json!({"template_name": "Standard", "purpose": "Onboarding", "tasks": standard})).await;
    t.ins(&hr, "ChecklistTemplate", json!({"template_name": "Engineering", "purpose": "Onboarding", "department": eng["id"], "tasks": [{"task": "Repository access", "assignee_role": "HR Manager", "due_days": 0}]})).await;
    t.ins(
        &hr,
        "ChecklistTemplate",
        json!({"template_name": "Exit", "purpose": "Offboarding", "tasks": [{"task": "Return laptop", "assignee_role": "HR Manager", "due_days": 0}]}),
    )
    .await;

    // Asha joins outside Engineering: the standard template, dated from her joining day, her manager named.
    let asha = t.employee("Asha", json!({"date_of_joining": "2026-11-20", "reports_to": mira["id"]})).await;
    let onb = t
        .ins(&hr, "EmployeeOnboarding", json!({"employee": asha["id"], "employee_name": "Asha Test", "company": t.c(), "date_of_joining": "2026-11-20"}))
        .await;
    let onb = t.get("EmployeeOnboarding", uid(&onb)).await;
    assert_eq!(onb["activities"].as_array().unwrap().len(), 5);
    assert_eq!(task(&onb, "Laptop")["due_date"], json!("2026-11-18"));
    assert_eq!(task(&onb, "Collect ID card")["due_date"], json!("2026-11-23"));
    assert_eq!(task(&onb, "Meet the team")["assignee"], json!("mira@hrchk.test"));
    assert_eq!(onb["status"], json!("Pending"));
    refused(t.k.run_action(&hr, "EmployeeOnboarding", uid(&onb), "apply_checklist", json!({})).await, "not available");

    // Mira sees it through her tasks and ticks hers, not HR's; she cannot approve her own.
    let theirs = t.list(&mira_ctx, "EmployeeOnboarding", json!({})).await;
    assert_eq!(theirs.len(), 1);
    let work = call(&t, Some(&mira_ctx), "GET", "work", &[], Value::Null).await.expect("work");
    let titles: Vec<&str> = work["items"].as_array().unwrap().iter().filter_map(|i| i["title"].as_str()).collect();
    assert_eq!(titles, ["Asha Test: Meet the team", "Asha Test: Sign policy", "Asha Test: Team lunch"]);
    let hr_work = call(&t, Some(&hr), "GET", "work", &[], Value::Null).await.expect("work");
    assert_eq!(hr_work["items"].as_array().unwrap().len(), 2, "the tasks of the HR Manager role");
    let onb = obj(json!(t.k.update(&mira_ctx, "EmployeeOnboarding", uid(&onb), obj(tick(&onb, "Meet the team", json!({"done": true}))), None).await.unwrap()));
    forbidden(t.k.update(&mira_ctx, "EmployeeOnboarding", uid(&onb), obj(tick(&onb, "Laptop", json!({"done": true}))), None).await);
    let onb = t.k.update(&mira_ctx, "EmployeeOnboarding", uid(&onb), obj(tick(&onb, "Sign policy", json!({"done": true}))), None).await.unwrap();
    refused(t.k.update(&mira_ctx, "EmployeeOnboarding", uid(&onb), obj(tick(&onb, "Sign policy", json!({"approved": true}))), None).await, "someone other");
    let onb = t.k.update(&hr, "EmployeeOnboarding", uid(&onb), obj(tick(&onb, "Sign policy", json!({"approved": true}))), None).await.unwrap();
    assert_eq!(task(&onb, "Sign policy")["approved_by"], json!("hr@hrchk.test"));
    // The ID card waits for the document.
    refused(t.k.update(&hr, "EmployeeOnboarding", uid(&onb), obj(tick(&onb, "Collect ID card", json!({"done": true}))), None).await, "document");
    t.ins(&hr, "EmployeeDocument", json!({"employee": asha["id"], "document_type": id_card["id"]})).await;
    let onb = t.k.update(&hr, "EmployeeOnboarding", uid(&onb), obj(tick(&onb, "Collect ID card", json!({"done": true}))), None).await.unwrap();
    assert_eq!(onb["status"], json!("In Process"));
    // Every required task done (the lunch is not required): complete.
    let onb = t.k.update(&hr, "EmployeeOnboarding", uid(&onb), obj(tick(&onb, "Laptop", json!({"done": true}))), None).await.unwrap();
    assert_eq!(onb["status"], json!("Completed"));

    // A hire into Engineering gets the Engineering onboarding from the offer.
    let designation = t.ins(&hr, "Designation", json!({"designation_name": "Engineer"})).await;
    let opening = t.ins(&hr, "JobOpening", json!({"job_title": "Engineer", "company": t.c(), "designation": designation["id"], "department": eng["id"]})).await;
    let applicant = t.ins(&hr, "JobApplicant", json!({"applicant_name": "Kiran Rao", "email_id": "kiran@mail.test", "job_opening": opening["id"]})).await;
    let offer = t
        .ins_submit(&hr, "JobOffer", json!({"job_applicant": applicant["id"], "company": t.c(), "department": eng["id"], "offer_date": "2026-10-10", "expected_joining_date": "2026-10-20"}))
        .await;
    t.act(&hr, "JobOffer", uid(&offer), "accept", json!({})).await;
    let kiran = t.act(&hr, "JobOffer", uid(&offer), "make_employee", json!({})).await;
    let kob = t.one("EmployeeOnboarding", json!({"employee": kiran["id"]})).await;
    let kob = t.get("EmployeeOnboarding", uid(&kob)).await;
    assert_eq!((kob["job_offer"].clone(), kob["activities"].as_array().unwrap().len()), (offer["id"].clone(), 1));
    assert_eq!(task(&kob, "Repository access")["due_date"], json!("2026-10-20"));

    // Its task is overdue (joined 20 October): one reminder to the HR manager, however often the upkeep runs.
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.unwrap();
    ferrum_app_hr::upkeep(&t.k, t.tenant).await.unwrap();
    assert_eq!(sends(&t, "hr.checklist_task_overdue").await, 1);

    // Notice given: the offboarding tasks are dated from the last working day.
    let sep = t.ins(&hr, "EmployeeSeparation", json!({"employee": asha["id"], "reason": "Resignation", "relieving_date": "2026-12-31"})).await;
    let sep = t.get("EmployeeSeparation", uid(&sep)).await;
    assert_eq!(task(&sep, "Return laptop")["due_date"], json!("2026-12-31"));
}

// ───────────────────────────── payroll formula context ─────────────────────────────

/// Made-up statutory rules as configuration only: a fund at a percent of pay up to a ceiling that changes by
/// year with the employer's share, a wage tax by bands on the projected year trued up to date less verified
/// savings, a levy by region and month from a table, an exemption as the least of three; each a formula over
/// the slip's context and the administrator's lookup tables.
async fn statutory_scenario() {
    let t = T::with("hrstat", &["payroll"]).await;
    let pm = t.user("pm@hrstat.test", &["Payroll Manager"]).await;
    let north = t.ins(&t.admin, "Branch", json!({"branch_name": "North Office", "region": "North"})).await;
    let emp = t.employee("Nia", json!({"branch": north["id"], "date_of_joining": "2021-08-15"})).await;
    t.ins(&t.admin, "PayrollPeriod", json!({"period_name": "2026-27", "company": t.c(), "start_date": "2026-04-01", "end_date": "2027-03-31"})).await;
    let table = |name: &str, rows: Value| json!({"table_name": name, "rows": rows});
    t.ins(
        &pm,
        "PayrollLookupTable",
        table("fund_ceiling", json!([{"effective_from": "2025-04-01", "amount": "5000"}, {"effective_from": "2026-04-01", "amount": "6000"}])),
    )
    .await;
    t.ins(
        &pm,
        "PayrollLookupTable",
        table(
            "wage_tax",
            json!([{"effective_from": "2026-01-01", "from_amount": "0", "to_amount": "30000", "rate": "0"},
                   {"effective_from": "2026-01-01", "from_amount": "30000", "to_amount": "60000", "rate": "10"},
                   {"effective_from": "2026-01-01", "from_amount": "60000", "rate": "20"}]),
        ),
    )
    .await;
    t.ins(
        &pm,
        "PayrollLookupTable",
        table(
            "levy",
            json!([{"effective_from": "2026-01-01", "key1": "North", "from_amount": "1000", "amount": "20"},
                   {"effective_from": "2026-01-01", "key1": "North", "key2": "5", "from_amount": "1000", "amount": "30"}]),
        ),
    )
    .await;
    refused(t.try_ins(&pm, "PayrollLookupTable", table("bad name", json!([]))).await, "table_name");
    let comp = |name: &str, abbr: &str, kind: &str, formula: &str, statistical: bool| {
        json!({"component_name": name, "abbr": abbr, "component_type": kind, "amount_based_on_formula": true, "formula": formula,
               "depends_on_payment_days": false, "statistical_component": statistical})
    };
    let ceiling = "min(PAY, lookup('fund_ceiling', 'amount', 0))";
    let made = [
        comp("Pay", "PAY", "Earning", "base", false),
        comp("Fund", "FUND", "Deduction", &format!("{ceiling} * 0.10"), false),
        comp("Levy", "LEVY", "Deduction", "lookup('levy', 'amount', gross, location.region, period.month)", false),
        comp("Wage Tax", "WT", "Deduction", "max(banded('wage_tax', ytd_total.gross + gross * period.left - verified.SAVE) - ytd.WT, 0) / period.left", false),
        comp("Last Wage Tax", "LWT", "Deduction", "previous.WT", true),
        comp("Savings Relief", "RELIEF", "Deduction", "min(declared.SAVE, PAY * 0.5, 2500)", true),
        comp("Long Service", "LONG", "Deduction", "years_between(employee.date_of_joining, period.end) >= 4 ? 1 : 0", true),
        comp("Employer Fund", "EFUND", "Employer Contribution", &format!("{ceiling} * 0.12"), false),
    ];
    let mut ids = Vec::new();
    for c in made {
        ids.push(t.ins(&pm, "SalaryComponent", c).await);
    }
    refused(t.try_ins(&pm, "SalaryComponent", comp("Year", "ytd", "Earning", "base", false)).await, "reserved");
    refused(t.try_ins(&pm, "SalaryComponent", comp("Odd", "ODD", "Earning", "nothing.here * 2", false)).await, "unknown name");
    let line = |c: &Doc| json!({"salary_component": c["id"]});
    let st = t
        .ins_submit(
            &pm,
            "SalaryStructure",
            json!({"structure_name": "Statutory", "company": t.c(), "payroll_frequency": "Monthly",
                   "earnings": [line(&ids[0])], "deductions": ids[1..7].iter().map(line).collect::<Vec<_>>(), "employer_contributions": [line(&ids[7])]}),
        )
        .await;
    t.ins_submit(&pm, "SalaryStructureAssignment", json!({"employee": emp["id"], "salary_structure": st["id"], "from_date": "2026-04-01", "base": "8000"}))
        .await;
    // The employee declares savings with a proof; HR verifies it.
    let period = t.one("PayrollPeriod", json!({"period_name": "2026-27"})).await;
    let save = t.ins(&pm, "EmployeeTaxExemptionCategory", json!({"category_name": "Savings", "code": "SAVE"})).await;
    let decl = t
        .ins_submit(
            &pm,
            "EmployeeTaxExemptionDeclaration",
            json!({"employee": emp["id"], "payroll_period": period["id"], "declarations": [{"exemption_category": save["id"], "amount": "3000", "proof": "https://files.example.test/receipt.pdf"}]}),
        )
        .await;
    assert_eq!(t.act(&pm, "EmployeeTaxExemptionDeclaration", uid(&decl), "verify_proofs", json!({})).await["verified"], json!(1));

    let slip = |start: &'static str, end: &'static str| {
        let (t, pm, e) = (&t, &pm, emp["id"].clone());
        async move { t.ins_submit(pm, "SalarySlip", json!({"employee": e, "start_date": start, "end_date": end})).await }
    };
    // April: 10% and 12% of this year's 6000 ceiling; the levy's any-month row; the year projected at
    // 8000 x 12 - 3000 = 93000 gives 3000 + 6600 of tax, a twelfth now.
    let april = slip("2026-04-01", "2026-04-30").await;
    let a = |s: &Doc, table: &str, abbr: &str| amount_of(s, table, abbr);
    assert_eq!(
        (a(&april, "deductions", "FUND"), a(&april, "employer_contributions", "EFUND"), a(&april, "deductions", "LEVY"), a(&april, "deductions", "WT")),
        (n("600"), n("720"), n("20"), n("800"))
    );
    assert_eq!((a(&april, "deductions", "RELIEF"), a(&april, "deductions", "LONG"), a(&april, "deductions", "LWT")), (n("2500"), n("1"), n("0")));
    // May: the month's own levy row; the tax trued up to what April took, over the 11 months left; the previous slip read.
    let may = slip("2026-05-01", "2026-05-31").await;
    assert_eq!((a(&may, "deductions", "LEVY"), a(&may, "deductions", "WT"), a(&may, "deductions", "LWT")), (n("30"), n("800"), n("800")));
    assert_eq!(dec(&may["net_pay"]), n("8000") - n("600") - n("30") - n("800"));
}

// ───────────────────────────── check-ins with a place ─────────────────────────────

/// An employee's own check-in carries a position, its accuracy, a photo and a device mark; the work location's
/// point and radius and its rule (or the shift's) decide: refused outside or without a position, marked when
/// the rule only warns; HR's own entries are not held to it.
async fn place_scenario() {
    let t = T::new("hrgeo").await;
    let me = t.user("geo@hrgeo.test", &["Employee"]).await;
    let site = t
        .ins(&t.admin, "Branch", json!({"branch_name": "Plant", "latitude": "10.5", "longitude": "20.25", "radius": 200, "check_in_place_rule": "Refuse"}))
        .await;
    let emp = t.employee("Geo", json!({"user": "geo@hrgeo.test", "branch": site["id"]})).await;
    // S13-A2 (the lead, 2 Dec): "the seven-day check-in rule applies to every caller, screens and the API alike (one path
    // for people and agents)": her own check-ins are of the last few days, not fixed November dates.
    let day = |back: i64| (chrono::Utc::now() - chrono::Duration::days(back)).format("%Y-%m-%d").to_string();
    let (d2, d3, d4, d5) = (format!("{}T09:00:00Z", day(4)), format!("{}T09:00:00Z", day(3)), day(2), format!("{}T09:00:00Z", day(1)));
    let punch = |time: &str, extra: Value| {
        let mut v = obj(json!({"employee": emp["id"], "log_type": "IN", "log_time": time}));
        v.extend(obj(extra));
        Value::Object(v)
    };
    let inside = t
        .ins(&me, "EmployeeCheckin", punch(&d2, json!({"latitude": "10.5009", "longitude": "20.25", "accuracy": "15", "photo": "https://files.example.test/selfie.jpg", "device_mark": "browser"})))
        .await;
    assert_eq!((inside["place_check"].clone(), dec(&inside["distance"])), (json!("Inside"), n("85")), "100 m less 15 m of accuracy");
    refused(t.try_ins(&me, "EmployeeCheckin", punch(&d3, json!({"latitude": "10.51", "longitude": "20.25"}))).await, "1112 metres away");
    refused(t.try_ins(&me, "EmployeeCheckin", punch(&format!("{d4}T09:00:00Z"), json!({}))).await, "without a position");
    // HR records a punch without a position.
    let by_hr = t.ins(&t.admin, "EmployeeCheckin", punch(&format!("{d4}T09:05:00Z"), json!({}))).await;
    assert!(by_hr["place_check"].is_null());
    // The shift only warns: outside is kept and marked.
    let shift = t.ins(&t.admin, "ShiftType", json!({"shift_name": "Field", "start_time": "09:00", "end_time": "18:00", "check_in_place_rule": "Warn"})).await;
    t.k.update(&t.admin, "Employee", uid(&emp), obj(json!({"default_shift": shift["id"]})), None).await.unwrap();
    let outside = t.ins(&me, "EmployeeCheckin", punch(&d5, json!({"latitude": "10.51", "longitude": "20.25"}))).await;
    assert_eq!(outside["place_check"], json!("Outside"));
}

// ───────────────────────────── recruiting as a pipeline ─────────────────────────────

/// A requisition approved through a policy the workspace sets opens the job; applicants move through the
/// workspace's stages (the job's own, else the defaults), each move kept, a Rejected stage needing a reason;
/// interviewers score the job's weighted criteria; an offer approved the same way, accepted, makes the employee
/// and moves the applicant to the Hired stage.
async fn pipeline_scenario() {
    let t = T::new("hrpipe").await;
    let policy = json!({"steps": [{"label": "HR manager", "approvers": {"role": "HR Manager"}}]});
    let op = |entity: &str| -> NewCustomization {
        serde_json::from_value(json!({"entity": entity, "op": {"op": "set_approval", "on": "submit", "approval": policy}})).unwrap()
    };
    t.k.batch_customizations(&t.admin, vec![op("JobRequisition"), op("JobOffer")], false).await.map_err(|(_, e)| describe(&e)).expect("the approval policies");
    // Signed in after the workspace set its policies.
    let hr = t.user("hr@hrpipe.test", &["HR Manager"]).await;
    let clerk = t.user("clerk@hrpipe.test", &["HR User"]).await;

    let designation = t.ins(&hr, "Designation", json!({"designation_name": "Analyst"})).await;
    let req = t
        .ins(
            &clerk,
            "JobRequisition",
            json!({"job_title": "Data Analyst", "company": t.c(), "designation": designation["id"], "vacancies": 2, "reason": "Growth"}),
        )
        .await;
    let asked = t.k.submit(&clerk, "JobRequisition", uid(&req), None).await.unwrap();
    assert_eq!(asked.get("_approval").map(|a| a["status"].clone()), Some(json!("pending")), "{asked:?}");
    assert!(t.list(&hr, "JobOpening", json!({})).await.is_empty(), "nothing opens before it is approved");
    t.k.decide_approval(&hr, "JobRequisition", uid(&req), true, None).await.unwrap();
    let req = t.get("JobRequisition", uid(&req)).await;
    let job = t.get("JobOpening", req["job_opening"].as_str().unwrap().parse().unwrap()).await;
    assert_eq!((job["job_title"].clone(), job["vacancies"].clone(), job["requisition"].clone()), (json!("Data Analyst"), json!(2), req["id"].clone()));
    t.k.update(&hr, "JobOpening", uid(&job), obj(json!({"criteria": [{"criterion": "Design", "weight": "2"}, {"criterion": "Coding", "weight": "1"}]})), None)
        .await
        .unwrap();

    // Default stages, and the job's own (which replace them for it).
    let stage = |name: &str, seq: i64, category: &str, job: Value| json!({"stage_name": name, "sequence": seq, "category": category, "job_opening": job});
    t.ins(&hr, "JobStage", stage("New", 1, "Screening", Value::Null)).await;
    let mine: Vec<Doc> = {
        let mut v = Vec::new();
        for (name, seq, cat) in
            [("Phone screen", 1, "Screening"), ("Case study", 2, "Interview"), ("Offer", 3, "Offer"), ("Hired", 4, "Hired"), ("Declined", 5, "Rejected")]
        {
            v.push(t.ins(&hr, "JobStage", stage(name, seq, cat, job["id"].clone())).await);
        }
        v
    };
    let other_job = t.ins(&hr, "JobOpening", json!({"job_title": "Other", "company": t.c(), "designation": designation["id"]})).await;
    let elsewhere = t.ins(&hr, "JobStage", stage("Elsewhere", 1, "Interview", other_job["id"].clone())).await;
    let app = t.ins(&hr, "JobApplicant", json!({"applicant_name": "Ravi Kumar", "email_id": "ravi@mail.test", "job_opening": job["id"]})).await;
    assert_eq!((app["stage"].clone(), app["stage_history"].as_array().unwrap().len()), (mine[0]["id"].clone(), 1), "the job's first stage");
    let app = t.k.update(&hr, "JobApplicant", uid(&app), obj(json!({"stage": mine[1]["id"]})), None).await.unwrap();
    assert_eq!(app["stage_history"].as_array().unwrap().len(), 2);
    refused(t.k.update(&hr, "JobApplicant", uid(&app), obj(json!({"stage": elsewhere["id"]})), None).await, "another job");
    refused(t.k.update(&hr, "JobApplicant", uid(&app), obj(json!({"stage": mine[4]["id"]})), None).await, "say why");

    // The scorecard: two interviewers on the job's weighted criteria.
    let panel = json!([{"interviewer": "a@hrpipe.test"}, {"interviewer": "b@hrpipe.test"}]);
    let iv = |scores: Value| json!({"job_applicant": app["id"], "interview_round": "Case", "scheduled_on": "2026-11-20T10:00:00Z", "interviewers": panel, "scores": scores});
    refused(t.try_ins(&hr, "Interview", iv(json!([{"interviewer": "a@hrpipe.test", "criterion": "Charm", "rating": 5}]))).await, "criteria");
    let done = t
        .ins(
            &hr,
            "Interview",
            iv(json!([{"interviewer": "a@hrpipe.test", "criterion": "Design", "rating": 4}, {"interviewer": "a@hrpipe.test", "criterion": "Coding", "rating": 5},
                      {"interviewer": "b@hrpipe.test", "criterion": "Design", "rating": 3}, {"interviewer": "b@hrpipe.test", "criterion": "Coding", "rating": 2}])),
        )
        .await;
    assert_eq!(dec(&done["weighted_score"]), n("3.5"), "(8 + 5 + 6 + 2) / 6");

    // The offer, approved, accepted: the employee, and the applicant at the Hired stage.
    let offer = t
        .ins(&clerk, "JobOffer", json!({"job_applicant": app["id"], "company": t.c(), "offer_date": "2026-11-25", "expected_joining_date": "2026-12-01"}))
        .await;
    assert_eq!(t.k.submit(&clerk, "JobOffer", uid(&offer), None).await.unwrap()["_approval"]["status"], json!("pending"));
    t.k.decide_approval(&hr, "JobOffer", uid(&offer), true, None).await.unwrap();
    t.act(&hr, "JobOffer", uid(&offer), "accept", json!({})).await;
    t.act(&hr, "JobOffer", uid(&offer), "make_employee", json!({})).await;
    let app = t.get("JobApplicant", uid(&app)).await;
    assert_eq!((app["stage"].clone(), app["status"].clone()), (mine[3]["id"].clone(), json!("Accepted")));
}

// ───────────────────────────── approvals the package ships ─────────────────────────────

/// A requisition asks the hiring manager's manager (an HR Manager when there is none); an offer an HR Manager and, by
/// salary band, whom Recruitment Settings names; a workspace that set its own policy keeps it. No customization applied.
async fn shipped_approvals() {
    let t = T::new("hrdefaults").await;
    let hr = t.user("hr@hrdefaults.test", &["HR Manager"]).await;
    let hr2 = t.user("hr2@hrdefaults.test", &["HR Manager"]).await;
    let clerk = t.user("clerk@hrdefaults.test", &["HR User"]).await;
    let director = t.user("director@hrdefaults.test", &["HR User"]).await;
    let boss_user = t.user("boss@hrdefaults.test", &[]).await;
    let boss = t.employee("Boss", json!({"user": "boss@hrdefaults.test"})).await;
    let lead = t.employee("Lead", json!({"reports_to": boss["id"]})).await;
    let loner = t.employee("Loner", json!({})).await;
    let designation = t.ins(&hr, "Designation", json!({"designation_name": "Analyst"})).await;
    let request = |manager: &Doc| json!({"job_title": "Analyst", "company": t.c(), "designation": designation["id"], "hiring_manager": manager["id"]});
    let steps = |d: &Doc| {
        d["_approval"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["state"] != json!("skipped"))
            .map(|s| s["label"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };

    // The hiring manager has a manager with a sign-in: they decide, an HR Manager does not.
    let req = t.ins(&clerk, "JobRequisition", request(&lead)).await;
    assert_eq!(req["manager_approver"], json!("boss@hrdefaults.test"));
    let asked = t.k.submit(&clerk, "JobRequisition", uid(&req), None).await.unwrap();
    assert_eq!((asked["_approval"]["status"].clone(), steps(&asked)), (json!("pending"), vec!["Hiring manager's manager".to_string()]), "{asked:?}");
    assert!(t.k.decide_approval(&hr, "JobRequisition", uid(&req), true, None).await.is_err(), "not an HR Manager's to decide");
    t.k.decide_approval(&boss_user, "JobRequisition", uid(&req), true, None).await.unwrap();
    assert!(t.get("JobRequisition", uid(&req)).await["job_opening"].is_string(), "approved: the job opens");

    // No manager above the hiring manager: an HR Manager.
    for manager in [&loner, &boss] {
        let req = t.ins(&clerk, "JobRequisition", request(manager)).await;
        assert_eq!(req["manager_approver"], Value::Null);
        let asked = t.k.submit(&clerk, "JobRequisition", uid(&req), None).await.unwrap();
        assert_eq!(steps(&asked), vec!["HR Manager".to_string()]);
        t.k.decide_approval(&hr2, "JobRequisition", uid(&req), true, None).await.unwrap();
        assert!(t.get("JobRequisition", uid(&req)).await["job_opening"].is_string());
    }

    // An offer: no bands, one HR Manager step.
    let applicant = t.ins(&hr, "JobApplicant", json!({"applicant_name": "Ravi Kumar", "email_id": "ravi@mail.test"})).await;
    let offer = |ctc: &str| json!({"job_applicant": applicant["id"], "designation": designation["id"], "company": t.c(), "offer_date": "2026-11-25", "expected_joining_date": "2026-12-01", "ctc": ctc});
    let o1 = t.ins(&clerk, "JobOffer", offer("1800000")).await;
    let asked = t.k.submit(&clerk, "JobOffer", uid(&o1), None).await.unwrap();
    assert_eq!(steps(&asked), vec!["HR Manager".to_string()], "empty bands");
    t.k.decide_approval(&hr, "JobOffer", uid(&o1), true, None).await.unwrap();
    assert_eq!(t.get("JobOffer", uid(&o1)).await["docstatus"], json!(1));

    // Bands: above the limit the person Recruitment Settings names decides too.
    t.ins(
        &hr,
        "RecruitmentSettings",
        json!({"offer_band_1_above": "1000000", "offer_band_1_approver": "boss@hrdefaults.test", "offer_band_2_above": "2500000", "offer_band_2_approver": "director@hrdefaults.test"}),
    )
    .await;
    let small = t.ins(&clerk, "JobOffer", offer("900000")).await;
    assert_eq!(steps(&t.k.submit(&clerk, "JobOffer", uid(&small), None).await.unwrap()), vec!["HR Manager".to_string()], "under the first band");
    t.k.decide_approval(&hr, "JobOffer", uid(&small), true, None).await.unwrap();
    let mid = t.ins(&clerk, "JobOffer", offer("1800000")).await;
    assert_eq!(steps(&t.k.submit(&clerk, "JobOffer", uid(&mid), None).await.unwrap()), vec!["HR Manager".to_string(), "Offer band 1".to_string()]);
    t.k.decide_approval(&hr, "JobOffer", uid(&mid), true, None).await.unwrap();
    assert_eq!(t.get("JobOffer", uid(&mid)).await["docstatus"], json!(0), "the band's approver is still to decide");
    assert!(t.k.decide_approval(&director, "JobOffer", uid(&mid), true, None).await.is_err(), "not this band's");
    t.k.decide_approval(&boss_user, "JobOffer", uid(&mid), true, None).await.unwrap();
    assert_eq!(t.get("JobOffer", uid(&mid)).await["docstatus"], json!(1));
    let big = t.ins(&clerk, "JobOffer", offer("3000000")).await;
    assert_eq!(steps(&t.k.submit(&clerk, "JobOffer", uid(&big), None).await.unwrap()).len(), 3, "both bands");

    // A workspace that set its own policy keeps it when the app is installed again.
    let mine = json!({"steps": [{"label": "Mine", "approvers": {"role": "HR User"}}]});
    let own: ferrum_kernel::customize::NewCustomization =
        serde_json::from_value(json!({"entity": "JobRequisition", "op": {"op": "set_approval", "on": "submit", "approval": mine}})).unwrap();
    t.k.batch_customizations(&t.admin, vec![own], false).await.map_err(|(_, e)| describe(&e)).expect("its own policy");
    t.k.install_packages(t.tenant, &["hr".into()]).await.expect("installed again");
    let (clerk, director) = (t.user("clerk2@hrdefaults.test", &["HR User"]).await, director);
    let req = t.ins(&clerk, "JobRequisition", request(&lead)).await;
    assert_eq!(steps(&t.k.submit(&clerk, "JobRequisition", uid(&req), None).await.unwrap()), vec!["Mine".to_string()], "its own, not the package's");
    let _ = director;
}

// ───────────── K0-5: a field group shows only on records a rule granting it reaches (S9 R13) ─────────────

/// Every grouped field of HR's records (`packages/hr/entities`), by entity and group. Payroll's and the connectors'
/// entities (salary structures, slips, loans, declarations, documents) have none: their rules decide whole records.
const GROUPED: &[(&str, &str, &[&str])] = &[
    ("Employee", "bank", &["salary_mode", "bank_name", "bank_account_no", "ifsc_code", "iban"]),
    ("Employee", "identity", &["tax_id", "national_id", "passport_number", "passport_valid_upto"]),
    ("Employee", "personal", &["date_of_birth", "blood_group"]),
    ("EmployeePromotion", "pay", &["revised_ctc"]),
    ("JobRequisition", "pay", &["lower_range", "upper_range"]),
    ("JobOpening", "pay", &["lower_range", "upper_range"]),
    ("JobOffer", "pay", &["ctc"]),
    ("Appraisal", "review", &["remarks"]),
];

/// An appraisal's lines (`AppraisalGoal`) in group `review`: they show where the appraisal's reaching rules' roles
/// grant `review` on the line entity.
const GOAL_REVIEW: [&str; 2] = ["manager_score", "manager_comments"];

/// The packages' roles' reading rules on those entities: over every record (`true`) or the holder's own, and the
/// groups each grants (`packages/*/package.yaml`).
const READS: &[(&str, &str, bool, &[&str])] = &[
    ("HR Manager", "Employee", true, &["bank", "identity", "personal"]),
    ("HR User", "Employee", true, &["identity", "personal"]),
    ("Employee", "Employee", false, &["bank", "identity", "personal"]),
    ("Payroll Manager", "Employee", true, &["bank", "identity", "personal"]),
    ("HR Manager", "EmployeePromotion", true, &["pay"]),
    ("HR User", "EmployeePromotion", true, &["pay"]),
    ("Employee", "EmployeePromotion", false, &["pay"]),
    ("HR Manager", "JobRequisition", true, &["pay"]),
    ("HR User", "JobRequisition", true, &["pay"]),
    ("HR Manager", "JobOpening", true, &["pay"]),
    ("HR User", "JobOpening", true, &["pay"]),
    ("Employee", "JobOpening", true, &[]),
    ("HR Manager", "JobOffer", true, &["pay"]),
    ("HR User", "JobOffer", true, &["pay"]),
    ("HR Manager", "Appraisal", true, &["review"]),
    ("HR User", "Appraisal", true, &["review"]),
    ("Employee", "Appraisal", false, &["review"]),
];

const HR_ROLES: [&str; 7] = ["HR Manager", "HR User", "Employee", "Payroll Manager", "Leave Approver", "Expense Approver", "Attendance Device"];

/// What a holder of `roles` should get of `group` on a record of `entity`, their own or another's: whether they reach
/// it, and whether the group shows on it.
fn expect(roles: &[&str], entity: &str, group: &str, own: bool) -> (bool, bool) {
    let rules: Vec<_> = READS.iter().filter(|r| r.1 == entity && roles.contains(&r.0) && (r.2 || own)).collect();
    (!rules.is_empty(), rules.iter().any(|r| r.3.contains(&group)))
}

/// Whether a list may filter and sort by `group`'s fields (none: the holder lists nothing of `entity`): a rule over
/// every record grants it, or each of their rules does.
fn filterable(roles: &[&str], entity: &str, group: &str) -> Option<bool> {
    let rules: Vec<_> = READS.iter().filter(|r| r.1 == entity && roles.contains(&r.0)).collect();
    (!rules.is_empty()).then(|| rules.iter().any(|r| r.2 && r.3.contains(&group)) || rules.iter().all(|r| r.3.contains(&group)))
}

/// Whether `doc` shows `fields` as `stored` holds them: all of them or none (left out, or masked); a mix is a leak.
fn shows(doc: &Doc, stored: &Doc, fields: &[&str], what: &str) -> bool {
    let same: Vec<bool> = fields.iter().map(|f| doc.get(*f).is_some_and(|v| !v.is_null() && v == &stored[*f])).collect();
    assert!(same.iter().all(|s| *s) || same.iter().all(|s| !*s), "{what}: some of {fields:?} show and some do not: {doc:?}");
    same[0]
}

/// The text values of `fields` in `stored` (six characters or more) that appear anywhere in `out`.
fn leaked(out: &impl serde::Serialize, stored: &Doc, fields: &[&str]) -> Vec<String> {
    let text = serde_json::to_string(out).unwrap();
    fields.iter().filter_map(|f| stored.get(*f).and_then(Value::as_str)).filter(|v| v.len() >= 6 && text.contains(*v)).map(str::to_string).collect()
}

/// A goal line's review fields show (all of them) or none do.
fn goals_show(ap: &Doc, stored: &Doc, what: &str) -> bool {
    let (rows, kept) = (ap["goals"].as_array().cloned().unwrap_or_default(), stored["goals"].as_array().unwrap());
    assert_eq!(rows.len(), kept.len(), "{what}: the goals");
    let all: Vec<bool> = rows.iter().zip(kept).map(|(r, k)| shows(r.as_object().unwrap(), k.as_object().unwrap(), &GOAL_REVIEW, what)).collect();
    assert!(all.iter().all(|s| *s) || all.iter().all(|s| !*s), "{what}: review shows on some goals only");
    all[0]
}

/// Grouped values for an employee, `tag` making them theirs.
fn grouped_values(tag: &str, n: usize) -> Value {
    json!({"salary_mode": "Cheque", "bank_name": format!("{tag} Savings Bank"), "bank_account_no": format!("{:012}", 770_000_000_000u64 + n as u64),
           "ifsc_code": format!("HDFC0{:06}", 770_000 + n), "iban": format!("DE{:020}", 89_000_000 + n), "tax_id": format!("{tag}X7777Q"), "national_id": format!("NAT-{tag}-7777"),
           "passport_number": format!("P{tag}77777"), "passport_valid_upto": "2037-07-07", "date_of_birth": "1977-07-07", "blood_group": "AB-"})
}

/// A role of the workspace's own, by its rules as a package writes them.
async fn own_role(t: &T, name: &str, rules: Value) {
    for r in rules.as_array().unwrap() {
        let p: ferrum_meta::PermissionDef = serde_json::from_value(r.clone()).unwrap();
        t.k.set_role_permission(&t.admin, name, &p).await.unwrap_or_else(|e| panic!("role {name}: {}", describe(&e)));
    }
}

/// HR's records with every grouped field filled: Otto's (no one's sign-in) and one employee per person of `people`,
/// each with a draft promotion and an appraisal of a started cycle (scored and remarked); a requisition, an opening and
/// an offer.
struct Grouped {
    t: T,
    emps: Vec<Doc>,
    promos: Vec<Doc>,
    appraisals: Vec<Doc>,
    jobs: Vec<(&'static str, Doc)>,
    /// Each record as it was made, by id.
    stored: HashMap<Uuid, Doc>,
    /// Each person signed in, in the order given.
    who: Vec<Ctx>,
}

impl Grouped {
    /// `people` sign-ins with their roles; record 0 of each list is Otto's, record i + 1 person i's.
    async fn new(slug: &str, people: &[(String, Vec<&str>)]) -> Grouped {
        let t = T::new(slug).await;
        let admin = t.admin.clone();
        let mut who = Vec::new();
        for (email, roles) in people {
            who.push(t.user(email, roles).await);
        }
        let eng = t.ins(&admin, "Designation", json!({"designation_name": "Engineer"})).await;
        let mut emps = vec![t.employee("Otto", grouped_values("OTTO", 0)).await];
        for (i, (email, _)) in people.iter().enumerate() {
            let mut v = grouped_values(&format!("P{i}"), i + 1);
            v["user"] = json!(email);
            emps.push(t.employee(&format!("P{i}"), v).await);
        }
        let mut promos = Vec::new();
        for e in &emps {
            promos.push(
                t.ins(
                    &admin,
                    "EmployeePromotion",
                    json!({"employee": e["id"], "promotion_date": "2026-10-01", "new_designation": eng["id"], "revised_ctc": "7777777"}),
                )
                .await,
            );
        }
        let tpl = t.ins(&admin, "AppraisalTemplate", json!({"template_title": "Core", "goals": [{"kra": "Delivery", "per_weightage": "100"}]})).await;
        let cycle = t.ins(&admin, "AppraisalCycle", json!({"cycle_name": "H2", "company": t.c(), "start_date": "2026-10-01", "end_date": "2027-03-31"})).await;
        t.act(&admin, "AppraisalCycle", uid(&cycle), "start", json!({"appraisal_template": tpl["id"]})).await;
        let mut appraisals = Vec::new();
        for (i, e) in emps.iter().enumerate() {
            let ap = t.one("Appraisal", json!({"employee": e["id"]})).await;
            let ap = t.get("Appraisal", uid(&ap)).await;
            let mut goals = ap["goals"].as_array().unwrap().clone();
            goals[0]["manager_score"] = json!("4");
            goals[0]["manager_comments"] = json!(format!("Review of {i} kept for the group"));
            let patch = json!({"goals": goals, "remarks": format!("Remarks on {i} kept for the group")});
            appraisals.push(t.k.update(&admin, "Appraisal", uid(&ap), obj(patch), None).await.unwrap_or_else(|e| panic!("appraisal: {}", describe(&e))));
        }
        let req = t
            .ins(
                &admin,
                "JobRequisition",
                json!({"job_title": "Engineer", "company": t.c(), "designation": eng["id"], "lower_range": "6600001", "upper_range": "6600002"}),
            )
            .await;
        let opening = t
            .ins(
                &admin,
                "JobOpening",
                json!({"job_title": "Engineer", "company": t.c(), "designation": eng["id"], "lower_range": "5500001", "upper_range": "5500002"}),
            )
            .await;
        let applicant =
            t.ins(&admin, "JobApplicant", json!({"applicant_name": "Kiran Rao", "email_id": "kiran@mail.test", "job_opening": opening["id"]})).await;
        let offer = t
            .ins(
                &admin,
                "JobOffer",
                json!({"job_applicant": applicant["id"], "company": t.c(), "designation": eng["id"], "offer_date": "2026-10-10", "ctc": "4400001"}),
            )
            .await;
        let jobs = vec![("JobRequisition", req), ("JobOpening", opening), ("JobOffer", offer)];
        let mut stored = HashMap::new();
        for (entity, d) in emps
            .iter()
            .map(|d| ("Employee", d))
            .chain(promos.iter().map(|d| ("EmployeePromotion", d)))
            .chain(appraisals.iter().map(|d| ("Appraisal", d)))
            .chain(jobs.iter().map(|(e, d)| (*e, d)))
        {
            stored.insert(uid(d), t.get(entity, uid(d)).await);
        }
        Grouped { t, emps, promos, appraisals, jobs, stored, who }
    }

    /// Person `i`'s own record of `entity` and Otto's, as the workspace holds them; for jobs, the one record (not theirs).
    fn records(&self, entity: &str, i: usize) -> Vec<(bool, Doc)> {
        let list = match entity {
            "Employee" => &self.emps,
            "EmployeePromotion" => &self.promos,
            "Appraisal" => &self.appraisals,
            _ => return vec![(false, self.stored[&uid(&self.jobs.iter().find(|j| j.0 == entity).unwrap().1)].clone())],
        };
        vec![(true, self.stored[&uid(&list[i + 1])].clone()), (false, self.stored[&uid(&list[0])].clone())]
    }
}

/// A patch that changes one field of `group` on `entity`.
fn group_patch(entity: &str, group: &str) -> Value {
    match (entity, group) {
        ("Employee", "bank") => json!({"bank_name": "Changed Bank"}),
        ("Employee", "identity") => json!({"national_id": "CHANGED-1"}),
        ("Employee", "personal") => json!({"blood_group": "O+"}),
        ("Appraisal", _) => json!({"remarks": "Changed remarks"}),
        ("JobOffer", _) => json!({"ctc": "1"}),
        ("EmployeePromotion", _) => json!({"revised_ctc": "1"}),
        _ => json!({"lower_range": "1"}),
    }
}

#[test]
fn no_pair_of_hr_roles_shows_a_grouped_field_beyond_its_rule() {
    run(async {
        let slug = "hrk05m";
        let mut sets: Vec<Vec<&str>> = HR_ROLES.iter().map(|r| vec![*r]).collect();
        for (i, a) in HR_ROLES.iter().enumerate() {
            for b in &HR_ROLES[i + 1..] {
                sets.push(vec![*a, *b]);
            }
        }
        let people: Vec<String> = (0..sets.len()).map(|i| format!("p{i}@{slug}.test")).collect();
        let g = Grouped::new(slug, &people.iter().cloned().zip(sets.iter().cloned()).collect::<Vec<_>>()).await;
        let t = &g.t;
        for (i, roles) in sets.iter().enumerate() {
            let who = g.who[i].clone();
            for (entity, group, fields) in GROUPED {
                let what = |own: bool| format!("{roles:?} on {} {entity} ({group})", if own { "their own" } else { "another's" });
                let ent_fields: Vec<&str> = fields.to_vec();
                for (own, stored) in g.records(entity, i) {
                    let (reach, show) = expect(roles, entity, group, own);
                    let got = t.k.get(&who, entity, uid(&stored), false).await;
                    if !reach {
                        assert!(got.is_err(), "{}: reached", what(own));
                    } else {
                        let doc = got.unwrap_or_else(|e| panic!("{}: {}", what(own), describe(&e)));
                        assert_eq!(shows(&doc, &stored, &ent_fields, &what(own)), show, "{}", what(own));
                        if *entity == "Appraisal" {
                            assert_eq!(goals_show(&doc, &stored, &what(own)), show, "{}: the goals' review", what(own));
                        }
                        if !show {
                            // The record's history tells none of it either.
                            let trail = t.k.audit_trail(&who, entity, uid(&stored)).await.unwrap_or_else(|e| panic!("{}: trail {}", what(own), describe(&e)));
                            assert!(
                                leaked(&trail, &stored, &ent_fields).is_empty(),
                                "{}: the trail tells {:?}",
                                what(own),
                                leaked(&trail, &stored, &ent_fields)
                            );
                        }
                    }
                    if !show {
                        // Nobody writes a group they do not see on the record.
                        let r = t.k.update(&who, entity, uid(&stored), obj(group_patch(entity, group)), None).await;
                        assert!(r.is_err(), "{}: wrote {:?}", what(own), r.map(|d| d.get("id").cloned()));
                    }
                }
                // Lists: no row shows the group where its rule does not grant it; filters and sorts as the set allows.
                let Some(may_filter) = filterable(roles, entity, group) else {
                    continue;
                };
                let q = ListQuery { limit: Some(500), ..Default::default() };
                let rows = t.k.list(&who, entity, &q).await.unwrap_or_else(|e| panic!("{roles:?} list {entity}: {}", describe(&e))).rows;
                for r in &rows {
                    let stored = &g.stored[&uid(r)];
                    let own = stored.get("employee_user").or(stored.get("user")).and_then(Value::as_str) == Some(people[i].as_str());
                    if !expect(roles, entity, group, own).1 {
                        assert!(!shows(r, stored, &ent_fields, &what(own)), "{}: a list row shows it", what(own));
                    }
                }
                let first = fields[0];
                let value = g.records(entity, i).pop().unwrap().1[first].clone();
                let filtered =
                    ListQuery { filters: ferrum_kernel::query::parse_filters(&json!([[first, "=", value]])).unwrap(), limit: Some(5), ..Default::default() };
                let sorted = ListQuery { sort: Some(format!("{first} desc")), limit: Some(5), ..Default::default() };
                for (how, q) in [("filter", filtered), ("sort", sorted)] {
                    let r = t.k.list(&who, entity, &q).await;
                    assert_eq!(r.is_ok(), may_filter, "{roles:?} may {how} {entity} by {first}: {:?}", r.err().map(|e| describe(&e)));
                }
                // An export holds what reading does, no more.
                let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
                if let Ok(page) = t.k.list_tx(&who, &mut tx, entity, &ListQuery { limit: Some(500), ..Default::default() }, ferrum_kernel::Action::Export).await
                {
                    for r in &page.rows {
                        let stored = &g.stored[&uid(r)];
                        let own = stored.get("employee_user").or(stored.get("user")).and_then(Value::as_str) == Some(people[i].as_str());
                        if !expect(roles, entity, group, own).1 {
                            assert!(!shows(r, stored, &ent_fields, &what(own)), "{}: an exported row shows it", what(own));
                        }
                    }
                }
                tx.rollback().await.unwrap();
            }
        }
        // Nothing anyone was refused changed a value.
        for (entity, group, fields) in GROUPED {
            for (_, stored) in g.records(entity, 0) {
                let fresh = t.get(entity, uid(&stored)).await;
                assert!(shows(&fresh, &stored, fields, "after"), "{entity} {group} changed");
            }
        }
    });
}

#[test]
fn an_hr_user_holding_their_own_employee_record_reads_no_one_else_s_bank_details() {
    run(async {
        let slug = "hrk05f";
        let g = Grouped::new(slug, &[(format!("me@{slug}.test"), vec!["HR User", "Employee"])]).await;
        let t = &g.t;
        let hr_user = g.who[0].clone();
        let bank = GROUPED[0].2;
        let (mine, otto) = (t.get("Employee", uid(&g.emps[1])).await, t.get("Employee", uid(&g.emps[0])).await);
        // Their own record: everything, bank details too, by the self-service rule.
        let own = t.k.get(&hr_user, "Employee", uid(&mine), false).await.unwrap();
        assert!(shows(&own, &mine, bank, "own"), "their own bank details");
        // Otto's: identity and personal details by the HR User rule, his bank details not at all (the last four of
        // the masked ones only).
        let his = t.k.get(&hr_user, "Employee", uid(&otto), false).await.unwrap();
        assert!(!shows(&his, &otto, bank, "Otto's"), "Otto's bank details: {his:?}");
        assert!(shows(&his, &otto, GROUPED[1].2, "Otto's identity"));
        assert!(his.get("bank_name").is_none() && his.get("ifsc_code").is_none() && his.get("salary_mode").is_none());
        assert_eq!(his["bank_account_no"], json!("•••• 0000"), "masked");
        assert!(leaked(&his, &otto, bank).is_empty());
        // Lists, filters, sorts, the export, the trail.
        let rows = t.list(&hr_user, "Employee", json!({})).await;
        let row = rows.iter().find(|r| r["id"] == otto["id"]).expect("Otto in the list");
        assert!(leaked(row, &otto, bank).is_empty(), "{row:?}");
        for f in bank {
            let by = ListQuery { filters: ferrum_kernel::query::parse_filters(&json!([[f, "=", otto[*f]]])).unwrap(), ..Default::default() };
            forbidden(t.k.list(&hr_user, "Employee", &by).await);
            forbidden(t.k.list(&hr_user, "Employee", &ListQuery { sort: Some(format!("{f} asc")), ..Default::default() }).await);
        }
        let exported = t.k.get_for_export(&hr_user, "Employee", uid(&otto)).await.expect("HR users export employees");
        assert!(leaked(&exported, &otto, bank).is_empty(), "{exported:?}");
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        let page = t.k.list_tx(&hr_user, &mut tx, "Employee", &ListQuery::default(), ferrum_kernel::Action::Export).await.unwrap();
        tx.rollback().await.unwrap();
        let his_row = page.rows.iter().find(|r| r["id"] == otto["id"]).expect("Otto exported");
        assert!(leaked(his_row, &otto, bank).is_empty(), "{his_row:?}");
        t.k.update(&t.admin, "Employee", uid(&otto), obj(json!({"bank_name": "Otto New Savings Bank"})), None).await.unwrap();
        let trail = t.k.audit_trail(&hr_user, "Employee", uid(&otto)).await.unwrap();
        assert!(leaked(&trail, &t.get("Employee", uid(&otto)).await, bank).is_empty() && leaked(&trail, &otto, bank).is_empty(), "{trail}");
        // Writing them: refused on Otto's record, and on their own (the self-service rule reads them only).
        for (rec, patch) in
            [(&otto, json!({"bank_name": "Changed"})), (&otto, json!({"bank_account_no": "000000000001"})), (&mine, json!({"bank_name": "Changed"}))]
        {
            assert!(t.k.update(&hr_user, "Employee", uid(rec), obj(patch.clone()), None).await.is_err(), "{patch}");
        }
        assert_eq!(t.get("Employee", uid(&mine)).await["bank_name"], mine["bank_name"]);
        // HR's reports: the bank remittance is not theirs to run, and a pay report shows no one's account.
        forbidden(t.report(&hr_user, "bank_remittance", &[]).await);
        let docs = t.report(&hr_user, "expiring_documents", &[]).await.expect("documents report");
        assert!(leaked(&docs, &otto, bank).is_empty());
    });
}

#[test]
fn a_line_s_review_shows_only_on_appraisals_a_rule_granting_it_reaches() {
    run(async {
        let slug = "hrk05l";
        // Vic holds self-service and a workspace's role reading every appraisal without their review.
        let g = Grouped::new(slug, &[(format!("vic@{slug}.test"), vec!["Employee"])]).await;
        let t = &g.t;
        own_role(t, "Appraisal Viewer", json!([{"entity": "Appraisal", "read": true}])).await;
        let vic_id = g.who[0].user;
        t.k.set_user_roles(&t.admin, vic_id, &["Employee".into(), "Appraisal Viewer".into()]).await.unwrap();
        let vic = t.k.load_ctx(t.tenant, vic_id, None, "it".into()).await.unwrap();
        let (mine, otto) = (t.get("Appraisal", uid(&g.appraisals[1])).await, t.get("Appraisal", uid(&g.appraisals[0])).await);
        let own = t.k.get(&vic, "Appraisal", uid(&mine), false).await.unwrap();
        assert!(shows(&own, &mine, &["remarks"], "own") && goals_show(&own, &mine, "own goals"), "their own review, lines too");
        let his = t.k.get(&vic, "Appraisal", uid(&otto), false).await.unwrap();
        assert!(!shows(&his, &otto, &["remarks"], "Otto's") && !goals_show(&his, &otto, "Otto's goals"), "{his:?}");
        let rows = t.list(&vic, "Appraisal", json!({})).await;
        let row = rows.iter().find(|r| r["id"] == otto["id"]).expect("Otto's appraisal listed");
        assert!(row.get("remarks").is_none() && row.get("goals").and_then(Value::as_array).is_none_or(|g| g.iter().all(|l| l.get("manager_score").is_none())));
        let by = |f: &str| ListQuery { filters: ferrum_kernel::query::parse_filters(&json!([[f, "=", "4"]])).unwrap(), ..Default::default() };
        forbidden(t.k.list(&vic, "Appraisal", &by("remarks")).await);
        assert!(t.k.list(&vic, "Appraisal", &by("goals.manager_score")).await.is_err(), "a line's review is no filter either");
        forbidden(t.k.list(&vic, "Appraisal", &ListQuery { sort: Some("remarks desc".into()), ..Default::default() }).await);
        let trail = t.k.audit_trail(&vic, "Appraisal", uid(&otto)).await.unwrap();
        assert!(!serde_json::to_string(&trail).unwrap().contains("kept for the group"), "{trail}");
        // Not written: the remarks, nor a goal's review.
        let mut goals = his["goals"].as_array().cloned().unwrap_or_default();
        goals[0]["manager_score"] = json!("1");
        for patch in [json!({"remarks": "Changed"}), json!({"goals": goals})] {
            assert!(t.k.update(&vic, "Appraisal", uid(&otto), obj(patch), None).await.is_err());
        }
        assert!(shows(&t.get("Appraisal", uid(&otto)).await, &otto, &["remarks"], "after"));
    });
}

#[test]
fn a_payroll_report_or_file_shows_bank_and_tax_details_only_to_those_who_read_everyone_s() {
    run(async {
        let slug = "hrk05r";
        let p = P::new(slug).await;
        let t = &p.t;
        let otto = p.hire("Otto", "60000").await;
        let mira = p.hire("Mira", "50000").await;
        t.k.update(
            &t.admin,
            "Employee",
            uid(&otto),
            obj(grouped_values("OTTO", 0)
                .as_object()
                .cloned()
                .map(|mut m| {
                    m.insert("salary_mode".into(), json!("Bank"));
                    Value::Object(m)
                })
                .unwrap()),
            None,
        )
        .await
        .unwrap();
        // A clerk of the workspace's who runs payroll without reading employees, and holds self-service too.
        own_role(
            t,
            "Payroll Clerk",
            json!([{"entity": "SalarySlip", "read": true}, {"entity": "PayrollEntry", "read": true, "write": true}, {"entity": "PayrollOpening", "read": true}]),
        )
        .await;
        let clerk = t.user(&format!("mira@{slug}.test"), &["Payroll Clerk", "Employee"]).await;
        t.k.update(&t.admin, "Employee", uid(&mira), obj(json!({"user": format!("mira@{slug}.test"), "tax_id": "MIRAX5555Q"})), None).await.unwrap();
        let run_id = p.run("2026-09-01", "2026-09-30", true).await;
        let otto = t.get("Employee", uid(&otto)).await;
        let secret = ["bank_name", "bank_account_no", "tax_id", "iban"];
        let tax = t.report(&clerk, "income_tax_deductions", &[("from_date", "2026-04-01"), ("to_date", "2027-03-31")]).await.expect("the tax report");
        assert!(leaked(&tax, &otto, &secret).is_empty(), "Otto's tax id: {tax}");
        assert!(tax["columns"].as_array().unwrap().iter().all(|c| c["name"] != json!("tax_id")), "no tax id column");
        let remit = t.report(&clerk, "bank_remittance", &[("payroll_entry", &run_id.to_string())]).await;
        assert!(remit.is_err(), "bank details for the clerk: {:?}", remit.map(|r| leaked(&r, &otto, &secret)));
        let file =
            t.k.run_action(
                &clerk,
                "PayrollEntry",
                run_id,
                "bank_file",
                json!({"from_account": "50100012345678", "from_bic": "HDFCINBB", "execution_date": "2026-10-01"}),
            )
            .await;
        assert!(file.is_err(), "a bank file for the clerk");
        assert_eq!(t.get("PayrollEntry", run_id).await["bank_file_rounds"].as_i64().unwrap_or(0), 0, "no round made");
        // Mira by herself: her own tax id on her own row.
        let mira_only = t.user(&format!("mira2@{slug}.test"), &["Employee"]).await;
        t.k.update(&t.admin, "Employee", uid(&mira), obj(json!({"user": format!("mira2@{slug}.test")})), None).await.unwrap();
        let mine = t.report(&mira_only, "income_tax_deductions", &[("from_date", "2026-04-01"), ("to_date", "2027-03-31")]).await.expect("her own");
        assert_eq!(mine["rows"].as_array().unwrap().len(), 1);
        assert_eq!(mine["rows"][0]["tax_id"], json!("MIRAX5555Q"));
        // The payroll manager reads everyone's.
        let all = t.report(&p.pm, "income_tax_deductions", &[("from_date", "2026-04-01"), ("to_date", "2027-03-31")]).await.unwrap();
        assert_eq!(row(&all, "employee_name", "Otto Test")["tax_id"], otto["tax_id"]);
    });
}

// ───────────── K0-6: an action that changes its record needs the right to change it ─────────────

#[test]
fn a_reader_cannot_write_a_bank_file_onto_a_payroll_run() {
    run(async {
        let slug = "hrk06b";
        let p = P::new(slug).await;
        let t = &p.t;
        p.hire("Otto", "60000").await;
        let run_id = p.run("2026-09-01", "2026-09-30", true).await;
        // Reads the runs and everyone's bank details; changes neither.
        own_role(
            t,
            "Payroll Auditor",
            json!([{"entity": "PayrollEntry", "read": true}, {"entity": "Employee", "read": true, "read_groups": ["bank", "identity", "personal"]}]),
        )
        .await;
        let auditor = t.user(&format!("audit@{slug}.test"), &["Payroll Auditor"]).await;
        let params = json!({"from_account": "50100012345678", "from_bic": "HDFCINBB", "execution_date": "2026-10-01"});
        let r = t.k.run_action(&auditor, "PayrollEntry", run_id, "bank_file", params.clone()).await;
        assert!(r.is_err(), "the auditor wrote a bank file onto the run: {r:?}");
        let pe = t.get("PayrollEntry", run_id).await;
        assert_eq!((pe["bank_file_rounds"].as_i64().unwrap_or(0), pe["last_bank_file"].as_str().unwrap_or("")), (0, ""), "nothing kept on the run");
        // The payroll manager, who changes runs, makes it.
        let file = t.k.run_action(&p.pm, "PayrollEntry", run_id, "bank_file", params).await.expect("the payroll manager's file");
        assert_eq!(file["payments"], json!(1));
    });
}

#[test]
fn a_reader_cannot_make_an_employee_from_an_offer() {
    run(async {
        let slug = "hrk06o";
        let t = T::new(slug).await;
        let hr = t.user(&format!("hr@{slug}.test"), &["HR Manager"]).await;
        let eng = t.ins(&hr, "Designation", json!({"designation_name": "Engineer"})).await;
        let opening = t.ins(&hr, "JobOpening", json!({"job_title": "Engineer", "company": t.c(), "designation": eng["id"]})).await;
        let applicant = t.ins(&hr, "JobApplicant", json!({"applicant_name": "Kiran Rao", "email_id": "kiran@mail.test", "job_opening": opening["id"]})).await;
        let offer =
            t.ins_submit(&hr, "JobOffer", json!({"job_applicant": applicant["id"], "company": t.c(), "offer_date": "2026-10-10", "ctc": "1800000"})).await;
        t.act(&hr, "JobOffer", uid(&offer), "accept", json!({})).await;
        // Reads offers and may add employees; changes no offer.
        own_role(
            &t,
            "Offer Reader",
            json!([{"entity": "JobOffer", "read": true}, {"entity": "JobApplicant", "read": true}, {"entity": "Employee", "read": true, "create": true}]),
        )
        .await;
        let reader = t.user(&format!("reader@{slug}.test"), &["Offer Reader"]).await;
        let r = t.k.run_action(&reader, "JobOffer", uid(&offer), "make_employee", json!({})).await;
        assert!(r.is_err(), "the reader made an employee: {r:?}");
        assert!(t.get("JobOffer", uid(&offer)).await.get("employee").is_none_or(Value::is_null), "the offer is unchanged");
        assert!(t.list(&t.admin, "Employee", json!({"first_name": "Kiran"})).await.is_empty(), "no employee made");
        let clerk = t.user(&format!("clerk@{slug}.test"), &["HR User"]).await;
        t.k.run_action(&clerk, "JobOffer", uid(&offer), "make_employee", json!({})).await.expect("an HR user, who changes offers, makes it");
    });
}

// ───────────── K0-7: a report groups, filters and shows only what its caller reads ─────────────

/// A workspace's role reading every employee with their department, gender and mobile number hidden.
async fn hiding_viewer(t: &T, email: &str) -> Ctx {
    own_role(
        t,
        "Headcount Viewer",
        json!([{"entity": "Employee", "read": true, "hide": ["department", "gender", "cell_number"]}, {"entity": "Company", "read": true}]),
    )
    .await;
    t.user(email, &["Headcount Viewer"]).await
}

/// A department and a designation, and Asha in both with a mobile number.
async fn asha_in_engineering(t: &T) -> (Doc, Doc) {
    let dept = t.ins(&t.admin, "Department", json!({"department_name": "Engineering", "company": t.c()})).await;
    let eng = t.ins(&t.admin, "Designation", json!({"designation_name": "Engineer"})).await;
    t.employee("Asha", json!({"department": dept["id"], "designation": eng["id"], "cell_number": "+919876543210"})).await;
    (dept, eng)
}

#[test]
fn a_report_refuses_grouping_by_a_field_the_caller_cannot_read() {
    run(async {
        let slug = "hrk07g";
        let t = T::new(slug).await;
        let (dept, _) = asha_in_engineering(&t).await;
        let viewer = hiding_viewer(&t, &format!("v@{slug}.test")).await;
        for g in ["Gender", "Department"] {
            forbidden(t.report(&viewer, "headcount", &[("group_by", g)]).await);
        }
        forbidden(t.report(&viewer, "employee_directory", &[("department", dept["id"].as_str().unwrap())]).await);
        let by = t.report(&viewer, "headcount", &[("group_by", "Designation")]).await.expect("a field they read");
        assert_eq!(row(&by, "group", "Engineer")["headcount"], json!(1));
        let hr = t.user(&format!("hr@{slug}.test"), &["HR Manager"]).await;
        t.report(&hr, "headcount", &[("group_by", "Gender")]).await.expect("HR managers group by any");
    });
}

#[test]
fn a_report_s_default_falls_back_to_a_readable_grouping() {
    run(async {
        let slug = "hrk07d";
        let t = T::new(slug).await;
        asha_in_engineering(&t).await;
        let viewer = hiding_viewer(&t, &format!("v@{slug}.test")).await;
        let out = t.report(&viewer, "headcount", &[]).await.expect("headcount without a grouping");
        assert_eq!(out["columns"][0]["label"], json!("Designation"), "the department, its default, is hidden from them");
        assert_eq!(row(&out, "group", "Engineer")["headcount"], json!(1));
        assert!(!serde_json::to_string(&out).unwrap().contains("Engineering"));
        let hr = t.user(&format!("hr@{slug}.test"), &["HR Manager"]).await;
        let theirs = t.report(&hr, "headcount", &[]).await.unwrap();
        assert_eq!((theirs["columns"][0]["label"].clone(), row(&theirs, "group", "Engineering")["headcount"].clone()), (json!("Department"), json!(1)));
    });
}

#[test]
fn a_report_leaves_out_columns_the_caller_cannot_read() {
    run(async {
        let slug = "hrk07c";
        let t = T::new(slug).await;
        asha_in_engineering(&t).await;
        let viewer = hiding_viewer(&t, &format!("v@{slug}.test")).await;
        let out = t.report(&viewer, "employee_directory", &[]).await.expect("the directory");
        let names: Vec<&str> = out["columns"].as_array().unwrap().iter().filter_map(|c| c["name"].as_str()).collect();
        assert!(!names.contains(&"department") && !names.contains(&"cell_number") && names.contains(&"designation"), "{names:?}");
        let text = serde_json::to_string(&out["rows"]).unwrap();
        assert!(!text.contains("9876543210") && !text.contains("Engineering"), "{text}");
        assert_eq!(row(&out, "employee_name", "Asha Test")["designation"], json!("Engineer"));
        let hr = t.user(&format!("hr@{slug}.test"), &["HR Manager"]).await;
        let theirs = t.report(&hr, "employee_directory", &[]).await.unwrap();
        assert_eq!(row(&theirs, "employee_name", "Asha Test")["cell_number"], json!("+919876543210"));
    });
}

// ───────────── hr-interapp-2: the ledger through ERP's operations ─────────────

/// Receipts of the gate for `capability` under `key` (HR's own key: the gate prefixes `hr:`).
async fn receipts(t: &T, capability: &str, key: &str) -> i64 {
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query_scalar("select count(*) from logic_effect where tenant_id = $1 and capability = $2 and effect_key = $3")
        .bind(t.tenant)
        .bind(capability)
        .bind(format!("hr:{key}"))
        .fetch_one(&mut *tx)
        .await
        .unwrap()
}

/// (entries, reversals, the reversals' dates) posted for one source record.
async fn entries_of(t: &T, entity: &str, id: Uuid) -> (i64, i64, Vec<chrono::NaiveDate>) {
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    let rows: Vec<(Option<Uuid>, chrono::NaiveDate)> =
        sqlx::query_as("select reversal_of, posting_date from journal_entry where tenant_id = $1 and source_entity = $2 and source_id = $3")
            .bind(t.tenant)
            .bind(entity)
            .bind(id)
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    let reversals: Vec<chrono::NaiveDate> = rows.iter().filter(|r| r.0.is_some()).map(|r| r.1).collect();
    (rows.len() as i64 - reversals.len() as i64, reversals.len() as i64, reversals)
}

#[test]
fn an_expense_claim_posts_once_through_erp_s_operation() {
    run(async {
        let t = T::new("hrlg1").await;
        let hr = t.user("hr@hrlg1.test", &["HR Manager"]).await;
        let e = t.employee("Eli", json!({})).await;
        let food = t.one("ExpenseClaimType", json!({"expense_type": "Food"})).await;
        let claim = t
            .ins(&hr, "ExpenseClaim", json!({"employee": e["id"], "posting_date": "2026-10-12", "expenses": [{"expense_date": "2026-10-12", "expense_type": food["id"], "amount": "300.00"}]}))
            .await;
        let id = uid(&claim);
        t.trans(&hr, "ExpenseClaim", id, "Approve").await.expect("approve");
        assert_eq!(entries_of(&t, "ExpenseClaim", id).await.0, 1, "one entry for the claim");
        let debit: Decimal = {
            let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
            sqlx::query_scalar("select total_debit from journal_entry where tenant_id = $1 and source_entity = 'ExpenseClaim' and source_id = $2")
                .bind(t.tenant)
                .bind(id)
                .fetch_one(&mut *tx)
                .await
                .unwrap()
        };
        assert_eq!(debit, n("300"));
        assert_eq!(receipts(&t, "accounting.company.post_entry", &format!("post:{id}")).await, 1, "posted through ERP's operation, under the claim's key");
        t.trans(&hr, "ExpenseClaim", id, "Cancel").await.expect("cancel");
        let (_, reversals, dates) = entries_of(&t, "ExpenseClaim", id).await;
        assert_eq!((reversals, dates), (1, vec![chrono::NaiveDate::from_ymd_opt(2026, 10, 12).unwrap()]), "dated like the claim, its period open");
        assert_eq!(receipts(&t, "accounting.company.reverse_entries", &format!("reverse:{id}")).await, 1);
        assert_eq!(t.gl("Administrative Expenses").await, Decimal::ZERO);
    });
}

#[test]
fn two_repayments_of_a_loan_on_one_day_post_two_entries() {
    run(async {
        let p = P::new("hrlg2").await;
        let asha = p.hire("Asha", "100000").await;
        let loan =
            p.t.ins_submit(
                &p.pm,
                "EmployeeLoan",
                json!({"employee": asha["id"], "loan_amount": "1000.00", "posting_date": "2026-08-25", "repayment_start_date": "2026-09-01",
                       "purpose": "Housing", "repayment_periods": 5}),
            )
            .await;
        let id = uid(&loan);
        p.t.act(&p.pm, "EmployeeLoan", id, "repay", json!({"amount": "200.00", "posting_date": "2026-08-28"})).await;
        p.t.act(&p.pm, "EmployeeLoan", id, "repay", json!({"amount": "300.00", "posting_date": "2026-08-28"})).await;
        assert_eq!(entries_of(&p.t, "EmployeeLoan", id).await.0, 3, "the disbursement and two repayments");
        assert_eq!(p.t.gl("Employee Loans").await, n("500"), "the second repayment is its own posting, not the first one's receipt");
        assert_eq!(receipts(&p.t, "accounting.company.post_entry", &format!("repay:{id}:1000")).await, 1);
        assert_eq!(receipts(&p.t, "accounting.company.post_entry", &format!("repay:{id}:800")).await, 1);
    });
}

#[test]
fn a_payroll_run_of_six_hundred_lines_posts_one_merged_entry() {
    run(async {
        let p = P::new("hrlg3").await;
        let t = &p.t;
        let withheld = t.account("Withholding Tax Payable").await;
        let mut earnings = Vec::new();
        let mut deductions = Vec::new();
        for (name, abbr, kind, formula) in [
            ("Basic", "B5", "Earning", "base * 0.5"),
            ("House Rent", "H5", "Earning", "base * 0.3"),
            ("Special", "S5", "Earning", "base * 0.2"),
            ("Welfare", "W5", "Deduction", "base * 0.01"),
            ("Canteen", "C5", "Deduction", "base * 0.02"),
        ] {
            let mut v = json!({"component_name": name, "abbr": abbr, "component_type": kind, "amount_based_on_formula": true, "formula": formula});
            if kind == "Deduction" {
                v["accounts"] = json!([{"company": t.c(), "account": withheld}]);
            }
            let c = t.ins(&p.pm, "SalaryComponent", v).await;
            let into = if kind == "Earning" { &mut earnings } else { &mut deductions };
            into.push(json!({"salary_component": c["id"]}));
        }
        let st = t
            .ins_submit(
                &p.pm,
                "SalaryStructure",
                json!({"structure_name": "Five", "company": t.c(), "payroll_frequency": "Monthly", "earnings": earnings, "deductions": deductions}),
            )
            .await;
        for i in 0..120 {
            let e = t.employee(&format!("E{i:03}"), json!({})).await;
            t.ins_submit(
                &p.pm,
                "SalaryStructureAssignment",
                json!({"employee": e["id"], "salary_structure": st["id"], "from_date": "2026-04-01", "base": "30000", "income_tax_slab": p.slab["id"]}),
            )
            .await;
        }
        let run_id = p.run("2026-09-01", "2026-09-30", true).await;
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        let entries: Vec<(Uuid, Decimal, Decimal)> = sqlx::query_as(
            "select id, total_debit, total_credit from journal_entry where tenant_id = $1 and source_entity = 'PayrollEntry' and source_id = $2",
        )
        .bind(t.tenant)
        .bind(run_id)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        assert_eq!(entries.len(), 1, "one entry for the run");
        assert_eq!(entries[0].1, entries[0].2, "debits equal credits");
        let doubled: i64 = sqlx::query_scalar(
            "select count(*) from (select account_id, cost_center_id, against_id from journal_line where tenant_id = $1 and entry_id = $2 \
             group by 1, 2, 3 having count(*) > 1) x",
        )
        .bind(t.tenant)
        .bind(entries[0].0)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(doubled, 0, "one line per account, cost center and slip: ERP merged the 600 component lines");
    });
}

#[test]
fn a_corrected_slip_s_journals_go_when_its_run_is_cancelled() {
    run(async {
        let p = P::new("hrlg4").await;
        let (asha, _ben) = (p.hire("Asha", "30000").await, p.hire("Ben", "30000").await);
        let run_id = p.run("2026-09-01", "2026-09-30", true).await;
        let slip = p.slip(&asha, "2026-09-01").await;
        p.correct(&slip).await;
        assert_eq!(receipts(&p.t, "accounting.company.post_entry", &format!("takeback:{}", uid(&slip))).await, 1, "its share taken back");
        p.t.k.cancel(&p.pm, "PayrollEntry", run_id, None).await.expect("cancel the run");
        let mut tx = p.t.k.db.tenant_tx(p.t.tenant).await.unwrap();
        let left: i64 =
            sqlx::query_scalar("select count(*) from (select account_id from journal_line where tenant_id = $1 group by 1 having sum(debit - credit) <> 0) x")
                .bind(p.t.tenant)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        assert_eq!(left, 0, "nothing of the slip or the run left unreversed");
    });
}

#[test]
fn without_erp_s_operation_the_claim_says_what_is_missing() {
    run(async {
        let t = T::on(older_accounting_kernel().await, "hrlg5", &["hr_erp", "payroll_erp"]).await;
        let hr = t.user("hr@hrlg5.test", &["HR Manager"]).await;
        let e = t.employee("Eli", json!({})).await;
        let food = t.one("ExpenseClaimType", json!({"expense_type": "Food"})).await;
        let claim = t
            .ins(&hr, "ExpenseClaim", json!({"employee": e["id"], "posting_date": "2026-10-12", "expenses": [{"expense_date": "2026-10-12", "expense_type": food["id"], "amount": "300"}]}))
            .await;
        refused(
            t.trans(&hr, "ExpenseClaim", uid(&claim), "Approve").await,
            "Posting to the ledger needs accounting.company.post_entry, which is not installed here",
        );
    });
}
