//! A new hire's mobile checked through the real Telecom (`ferrum-app-telecom`, package `hr_telecom`) and its simulator,
//! against a real PostgreSQL (`FERRUM_HR_TEST_DATABASE_URL`, reset first: never beside another HR suite). The simulator's
//! magic numbers: +447700900400 is a mobile, +447700900401 a landline.

use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, ListQuery, SiteRequest};
use ferrum_meta::Catalog;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

const PASSWORD: &str = "Correct-Horse-9";
const MOBILE: &str = "+447700900400";
const LANDLINE: &str = "+447700900401";

/// HR's connector packages with apps this suite does not load.
const ELSEWHERE: &[&str] = &["hr_sign", "hr_forms"];

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}
fn uid(doc: &Doc) -> Uuid {
    doc["id"].as_str().unwrap().parse().unwrap()
}

fn opener(url: &str) -> ferrum_kernel::vault::Opener {
    ferrum_kernel::vault::Opener {
        database_url: url.to_string(),
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    }
}

/// `ctx` as a person at a screen (the platform's test kit's `at_screen`).
async fn at_screen(k: &Kernel, ctx: &Ctx) -> Ctx {
    use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
    let entry = Arc::new(Entry { zones: Arc::new(Zones::default()), placed: Placed::Nowhere, address: "10.1.2.3".into(), credential: Credential::Cookie });
    k.request_ctx_as(ctx.tenant, ctx.user, None, ctx.request_id.clone(), &entry, true).await.expect("at a screen")
}

struct U {
    k: Arc<Kernel>,
    admin: Ctx,
    tenant: Uuid,
    company: Uuid,
}

impl U {
    async fn insert(&self, entity: &str, v: Value) -> Doc {
        self.k.insert(&self.admin, entity, obj(v)).await.unwrap_or_else(|e| panic!("insert {entity}: {e:?}"))
    }
    async fn get(&self, entity: &str, id: Uuid) -> Doc {
        self.k.get(&self.admin, entity, id, false).await.unwrap_or_else(|e| panic!("get {entity}: {e:?}"))
    }
    async fn one(&self, entity: &str, filters: Value) -> Doc {
        let q = ListQuery { filters: ferrum_kernel::query::parse_filters(&filters).unwrap(), limit: Some(500), ..Default::default() };
        let rows = self.k.list(&self.admin, entity, &q).await.unwrap_or_else(|e| panic!("list {entity}: {e:?}")).rows;
        assert_eq!(rows.len(), 1, "{entity} {filters}");
        rows[0].clone()
    }
    async fn count(&self, sql: &'static str, bind: impl ToString) -> i64 {
        let mut tx = self.k.db.system_tx().await.unwrap();
        sqlx::query_scalar(sql).bind(self.tenant).bind(bind.to_string()).fetch_one(&mut *tx).await.unwrap()
    }
    async fn sql(&self, sql: &'static str, id: Uuid, value: &str) {
        let mut tx = self.k.db.system_tx().await.unwrap();
        sqlx::query(sql).bind(self.tenant).bind(id).bind(value).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    async fn employee(&self, first: &str, cell: &str, user: Option<&str>) -> Uuid {
        let mut v =
            json!({"first_name": first, "last_name": "Test", "company": self.company.to_string(), "date_of_joining": "2024-06-01", "cell_number": cell});
        if let Some(u) = user {
            v["user"] = json!(u);
        }
        uid(&self.insert("Employee", v).await)
    }
    async fn act(&self, employee: Uuid, action: &str, params: Value) -> Result<Value, Error> {
        self.k.run_action(&self.admin, "Employee", employee, action, params).await
    }
    /// Telecom's jobs (the simulator answers a second later) and the events they raise, until nothing is left.
    async fn settle(&self) {
        for _ in 0..10 {
            let mut tx = self.k.db.system_tx().await.expect("tx");
            sqlx::query("update job set run_at = now() where status = 'queued' and run_at > now()").execute(&mut *tx).await.expect("jobs due");
            tx.commit().await.expect("commit");
            let mut ran = 0;
            while let Ok(n) = self.k.run_jobs_once(4).await {
                if n == 0 {
                    break;
                }
                ran += n;
            }
            while let Ok(n) = self.k.dispatch_outbox_once().await {
                if n == 0 {
                    break;
                }
                ran += n;
            }
            if ran == 0 {
                return;
            }
        }
    }
    /// Telecom's event about a verification, as `verify::status_event` shapes it.
    async fn verification_event(&self, verification: &str, state: &str, simulated: bool, sandbox: bool) {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        let payload = json!({"verification": verification, "state": state, "client_ref": null, "seq": 9, "at": chrono::Utc::now().to_rfc3339(),
                             "simulated": simulated, "sandbox": sandbox});
        ferrum_kernel::outbox::enqueue(&mut tx, self.tenant, "telecom.verification_status", Some("TelecomVerification"), verification.parse().ok(), payload)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        self.settle().await;
    }
    /// The code the simulator sent for a verification, read as its sandbox console shows the text that went out.
    async fn code_sent(&self, verification: &str) -> String {
        self.settle().await;
        let v = self.get("TelecomVerification", verification.parse().unwrap()).await;
        let email = format!("mgr-{}@hrphone.test", Uuid::now_v7().simple());
        let user = self.k.create_user(&self.admin, &email, "Telecom Manager", None, &["Telecom Manager".to_string()], false).await.expect("a manager");
        let mgr = at_screen(&self.k, &self.k.load_ctx(self.tenant, user, None, "it".into()).await.expect("ctx")).await;
        let site = self.k.hooks.site("telecom").cloned().expect("telecom's site");
        let req = SiteRequest {
            tenant: self.tenant,
            user: Some(mgr),
            method: "GET".into(),
            path: format!("/sim/messages/{}/as-sent", v["last_message"].as_str().expect("a message")),
            query: Map::new(),
            headers: Map::new(),
            body: vec![],
            client_ip: "10.1.2.3".into(),
        };
        let r = site.handle(&self.k, req).await.expect("the text as sent");
        let body: Value = serde_json::from_slice(&r.body).unwrap();
        body["text"].as_str().expect("its text").chars().filter(char::is_ascii_digit).collect()
    }
}

#[test]
fn mobiles_checked_with_telecom() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    ferrum_kernel::env::set(HashMap::from([("FERRUM_TELECOM_SIMULATOR_OPEN".to_string(), Some("true".to_string()))]));
    let url = std::env::var("FERRUM_HR_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_hr_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 20, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    packages.extend(ferrum_app_hr::packages().expect("HR's packages").into_iter().filter(|p| !ELSEWHERE.contains(&p.name())));
    packages.extend(ferrum_app_telecom::packages().expect("Telecom's packages"));
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    hooks.app("erp", &[], ferrum_app_erp::register);
    let hr_packages: Vec<String> =
        ferrum_app_hr::packages().unwrap().iter().map(|p| p.name().to_string()).filter(|p| !ELSEWHERE.contains(&p.as_str())).collect();
    hooks.app("hr", &hr_packages, ferrum_app_hr::register);
    hooks.own("hr", &hr_packages);
    let telecom: Vec<String> = ferrum_app_telecom::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("telecom", &[], ferrum_app_telecom::register);
    hooks.own("telecom", &telecom);
    // Telecom's simulator connects only on a server that knows its own address; nothing listens there.
    let settings = KernelSettings {
        connection_hosts: vec!["127.0.0.1".into()],
        public_url: Some("http://127.0.0.1:9".into()),
        webhooks_allow_private: true,
        ..Default::default()
    };
    let k = Kernel::boot(db, Catalog::from_packages(packages).expect("catalog"), hooks, settings, None).await.expect("boot");
    ferrum_domain::maintenance(&k).await.expect("maintenance");

    let u = workspace(&k, "hrphone", &["hr", "telecom", "hr_telecom"]).await;
    ferrum_app_telecom::maintenance(&k, u.tenant).await.expect("telecom's upkeep");
    u.settle().await;
    let account = u.one("TelecomAccount", json!({})).await;
    if account["default_text_sender"].is_null() {
        let admin = at_screen(&k, &u.admin).await;
        k.run_action(&admin, "TelecomAccount", uid(&account), "connect_channels", json!({"kinds": "text"})).await.expect("connect");
        u.settle().await;
    }
    let asha = a_verified_mobile_is_marked_once(&u).await;
    a_landline_is_refused_before_a_code_goes(&u).await;
    a_simulated_approval_in_production_marks_nothing(&u).await;
    a_verification_of_another_purpose_marks_nothing(&u).await;
    a_changed_number_is_unverified(&u, asha).await;
    a_wrong_code_answers_not_approved_and_keeps_code_sent(&u).await;
    an_employee_verifies_only_their_own(&u).await;
    let plain = workspace(&k, "hrnophone", &["hr"]).await;
    without_telecom_the_buttons_are_absent(&plain).await;
}

async fn workspace(k: &Arc<Kernel>, slug: &str, packages: &[&str]) -> U {
    let email = format!("admin@{slug}.test");
    let tenant = k
        .create_tenant(NewTenant {
            slug: slug.into(),
            name: format!("{slug} Ltd"),
            admin_email: email.clone(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: packages.iter().map(|p| p.to_string()).collect(),
            settings: Some(json!({"timezone": "Etc/UTC"})),
        })
        .await
        .expect("tenant");
    let session = k.login(slug, &email, PASSWORD).await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let mut u = U { k: k.clone(), admin, tenant, company: Uuid::nil() };
    let inr = u.one("Currency", json!({"code": "INR"})).await;
    u.company = uid(&u.insert("Company", json!({"company_name": "Phone Ltd", "abbr": "PH", "default_currency": inr["id"]})).await);
    u
}

/// Checking, then a code to the mobile, the right code approved, and Verified once: the Approved event again changes
/// nothing.
async fn a_verified_mobile_is_marked_once(u: &U) -> Uuid {
    let asha = u.employee("Asha", MOBILE, None).await;
    assert_eq!(u.act(asha, "verify_mobile", json!({})).await.expect("checking")["state"], json!("Checking"));
    u.settle().await;
    let e = u.get("Employee", asha).await;
    assert_eq!(e["hrt_mobile_state"], json!("Code Sent"), "{e:?}");
    let verification = e["hrt_verification"].as_str().expect("a verification").to_string();
    assert_eq!(u.get("TelecomVerification", verification.parse().unwrap()).await["purpose"], json!(format!("hr.mobile:{asha}")));
    let code = u.code_sent(&verification).await;
    let said = u.act(asha, "confirm_mobile", json!({"code": code})).await.expect("checked");
    assert_eq!(said["approved"], json!(true), "{said}");
    u.settle().await;
    let e = u.get("Employee", asha).await;
    assert_eq!(e["hrt_mobile_state"], json!("Verified"), "{e:?}");
    assert!(e["hrt_mobile_verified_at"].is_string());
    let (at, version) = (e["updated_at"].clone(), e["version"].clone());
    u.verification_event(&verification, "Approved", true, true).await;
    let e = u.get("Employee", asha).await;
    assert_eq!((e["updated_at"].clone(), e["version"].clone()), (at, version), "the Approved event again changes nothing");
    asha
}

/// A landline is said to be one, and no code goes.
async fn a_landline_is_refused_before_a_code_goes(u: &U) {
    let ben = u.employee("Ben", LANDLINE, None).await;
    u.act(ben, "verify_mobile", json!({})).await.expect("checking");
    u.settle().await;
    assert_eq!(u.get("Employee", ben).await["hrt_mobile_state"], json!("Not a Mobile"));
    assert_eq!(u.count("select count(*) from e_telecom_verification where tenant_id = $1 and purpose = $2", format!("hr.mobile:{ben}")).await, 0, "no code");
}

/// A verification of `purpose` to the mobile, approved with the code the simulator sent; `employee` set waiting on it.
async fn waiting_on_approved(u: &U, employee: Uuid, purpose: &str) -> String {
    let admin = at_screen(&u.k, &u.admin).await;
    let v = u.k.insert(&admin, "TelecomVerification", obj(json!({"to_address": MOBILE, "channel": "sms", "purpose": purpose}))).await.expect("a check");
    let vid = v["id"].as_str().unwrap().to_string();
    let code = u.code_sent(&vid).await;
    u.k.run_action(&admin, "TelecomVerification", uid(&v), "check", json!({"code": code})).await.expect("approved");
    u.settle().await;
    u.sql("update e_employee set hrt_mobile_state = 'Code Sent', hrt_verification = $3 where tenant_id = $1 and id = $2", employee, &vid).await;
    u.sql("update e_employee set hrt_mobile_checked = $3 where tenant_id = $1 and id = $2", employee, MOBILE).await;
    vid
}

/// An approval the simulator made, heard in a workspace that is not a sandbox, marks nothing.
async fn a_simulated_approval_in_production_marks_nothing(u: &U) {
    let cy = u.employee("Cy", MOBILE, None).await;
    let vid = waiting_on_approved(u, cy, &format!("hr.mobile:{cy}")).await;
    u.verification_event(&vid, "Approved", true, false).await;
    assert_eq!(u.get("Employee", cy).await["hrt_mobile_state"], json!("Code Sent"));
}

/// An approved verification of another purpose (a shop's cash on delivery) does not verify the employee.
async fn a_verification_of_another_purpose_marks_nothing(u: &U) {
    let dee = u.employee("Dee", MOBILE, None).await;
    let vid = waiting_on_approved(u, dee, "checkout.cash_on_delivery").await;
    u.verification_event(&vid, "Approved", true, true).await;
    assert_eq!(u.get("Employee", dee).await["hrt_mobile_state"], json!("Failed"), "not Verified");
}

/// A verified number changed: the check is gone with it.
async fn a_changed_number_is_unverified(u: &U, asha: Uuid) {
    u.k.update(&u.admin, "Employee", asha, obj(json!({"cell_number": "+447700900402"})), None).await.expect("a new number");
    let e = u.get("Employee", asha).await;
    for f in ["hrt_mobile_state", "hrt_mobile_verified_at", "hrt_mobile_checked", "hrt_lookup", "hrt_verification"] {
        assert!(e[f].is_null(), "{f}: {e:?}");
    }
}

async fn a_wrong_code_answers_not_approved_and_keeps_code_sent(u: &U) {
    let eve = u.employee("Eve", MOBILE, None).await;
    u.act(eve, "verify_mobile", json!({})).await.expect("checking");
    u.settle().await;
    let verification = u.get("Employee", eve).await["hrt_verification"].as_str().expect("a code was sent").to_string();
    let code = u.code_sent(&verification).await;
    let wrong: String = code.chars().map(|c| if c == '9' { '0' } else { char::from(c as u8 + 1) }).collect();
    let said = u.act(eve, "confirm_mobile", json!({"code": wrong})).await.expect("one attempt");
    assert_eq!(said["approved"], json!(false), "{said}");
    u.settle().await;
    assert_eq!(u.get("Employee", eve).await["hrt_mobile_state"], json!("Code Sent"));
}

/// An employee checks their own number, never a colleague's.
async fn an_employee_verifies_only_their_own(u: &U) {
    let id = u.k.create_user(&u.admin, "fay@hrphone.test", "Fay", Some(PASSWORD), &["Employee".to_string()], false).await.expect("Fay");
    let fay = u.k.load_ctx(u.tenant, id, None, "it".into()).await.expect("ctx");
    u.employee("Fay", MOBILE, Some("fay@hrphone.test")).await;
    let gus = u.employee("Gus", MOBILE, None).await;
    let r = u.k.run_action(&fay, "Employee", gus, "verify_mobile", json!({})).await;
    assert!(matches!(r, Err(Error::Forbidden(_)) | Err(Error::NotFound(_))), "{r:?}");
    assert!(u.get("Employee", gus).await["hrt_mobile_state"].is_null());
}

async fn without_telecom_the_buttons_are_absent(u: &U) {
    let schema = u.k.registry.schema(u.tenant).await.unwrap();
    let e = schema.entity("Employee").expect("Employee");
    assert!(!e.def.actions.iter().any(|a| a.name == "verify_mobile" || a.name == "confirm_mobile"));
    assert!(e.field("hrt_mobile_state").is_none());
}
