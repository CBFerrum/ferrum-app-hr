//! Engagement surveys through the real Forms (`ferrum-app-forms`, package `hr_forms`) against a real PostgreSQL
//! (`FERRUM_HR_TEST_DATABASE_URL`, reset first: never beside another HR suite): a cycle invites every active employee
//! once, results come back by department with groups under five not shown, and nothing in HR names who was asked.

use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, ListQuery, SiteRequest};
use ferrum_meta::Catalog;
use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const PASSWORD: &str = "Correct-Horse-9";

/// HR's connector packages with apps this suite does not load.
const ELSEWHERE: &[&str] = &["hr_sign", "hr_telecom"];

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}
fn uid(doc: &Doc) -> Uuid {
    doc["id"].as_str().unwrap().parse().unwrap()
}

/// The mail the workspace sends, kept: an invitation's link is in it.
#[derive(Default)]
struct TestMailer(Mutex<Vec<(String, String)>>);

#[async_trait::async_trait]
impl ferrum_kernel::Mailer for TestMailer {
    async fn send(&self, to: &str, _subject: &str, html: &str) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().push((to.to_string(), html.to_string()));
        Ok(())
    }
}

fn opener(url: &str) -> ferrum_kernel::vault::Opener {
    ferrum_kernel::vault::Opener {
        database_url: url.to_string(),
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    }
}

struct U {
    k: Arc<Kernel>,
    admin: Ctx,
    tenant: Uuid,
    company: Uuid,
    mail: Arc<TestMailer>,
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
    async fn user(&self, email: &str, roles: &[&str]) -> Ctx {
        let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
        let id = self.k.create_user(&self.admin, email, email, Some(PASSWORD), &roles, false).await.unwrap_or_else(|e| panic!("user {email}: {e:?}"));
        self.k.load_ctx(self.tenant, id, None, "it".into()).await.expect("user ctx")
    }
    async fn text(&self, sql: &'static str, bind: impl ToString) -> String {
        let mut tx = self.k.db.system_tx().await.unwrap();
        sqlx::query_scalar(sql).bind(self.tenant).bind(bind.to_string()).fetch_one(&mut *tx).await.unwrap()
    }
    async fn count(&self, sql: &'static str, bind: impl ToString) -> i64 {
        let mut tx = self.k.db.system_tx().await.unwrap();
        sqlx::query_scalar(sql).bind(self.tenant).bind(bind.to_string()).fetch_one(&mut *tx).await.unwrap()
    }
    async fn drain(&self) {
        for _ in 0..50 {
            if self.k.dispatch_outbox_once().await.expect("outbox") == 0 {
                return;
            }
        }
        panic!("the outbox does not drain");
    }
    /// A published, anonymous survey of one rating question, its groups `groups`.
    async fn survey(&self, title: &str, anonymous: bool, groups: &str, publish: bool) -> Uuid {
        let f = uid(&self
            .insert(
                "Form",
                json!({"title": title, "kind": "Survey", "anonymous": anonymous, "group_fields": groups, "min_fill_seconds": 0, "survey_cooldown_days": 0,
                       "questions": [{"key": "mood", "label": "How do you feel about work?", "question_type": "rating", "required": true}]}),
            )
            .await);
        if publish {
            self.k.run_action(&self.admin, "Form", f, "publish", json!({})).await.expect("published");
        }
        f
    }
    async fn cycle(&self, name: &str, form: Uuid) -> Uuid {
        uid(&self.insert("EngagementCycle", json!({"cycle_name": name, "company": self.company.to_string(), "form": form.to_string()})).await)
    }
    /// Answers through the invitation mailed to `to`: its link opens the form, and the answer goes with it.
    async fn answer(&self, to: &str, slug: &str, mood: i64) {
        let html = self
            .mail
            .0
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(t, h)| t == to && h.contains("?i="))
            .map(|(_, h)| h.clone())
            .unwrap_or_else(|| panic!("no invitation mailed to {to}"));
        let token: String =
            html.split("?i=").nth(1).unwrap().chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.').collect();
        let site = self.k.hooks.site("forms").expect("the forms site").clone();
        let call = |method: &str, path: String, query: Map<String, Value>, body: Option<Value>| SiteRequest {
            tenant: self.tenant,
            user: None,
            method: method.into(),
            path,
            query,
            headers: Map::new(),
            body: body.map(|b| b.to_string().into_bytes()).unwrap_or_default(),
            client_ip: "203.0.113.7".into(),
        };
        let mut q = Map::new();
        q.insert("i".into(), json!(token));
        let opened = site.handle(&self.k, call("GET", format!("/f/{slug}"), q, None)).await.expect("the link opens");
        let session = serde_json::from_slice::<Value>(&opened.body).unwrap()["token"].as_str().unwrap().to_string();
        let sent = site
            .handle(
                &self.k,
                call("POST", format!("/f/{slug}/responses"), Map::new(), Some(json!({"token": session, "invitation": token, "answers": {"mood": mood}}))),
            )
            .await
            .expect("answered");
        assert_eq!(sent.status, 201, "{}", String::from_utf8_lossy(&sent.body));
    }
}

#[test]
fn engagement_surveys() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url = std::env::var("FERRUM_HR_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_hr_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 20, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    packages.extend(ferrum_app_hr::packages().expect("HR's packages").into_iter().filter(|p| !ELSEWHERE.contains(&p.name())));
    // Forms alone: its connectors with Sign and Payments are its own suite's.
    packages.extend(ferrum_app_forms::packages().expect("Forms' packages").into_iter().filter(|p| p.name() == "forms"));
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    hooks.app("erp", &[], ferrum_app_erp::register);
    let hr_packages: Vec<String> =
        ferrum_app_hr::packages().unwrap().iter().map(|p| p.name().to_string()).filter(|p| !ELSEWHERE.contains(&p.as_str())).collect();
    hooks.app("hr", &hr_packages, ferrum_app_hr::register);
    hooks.own("hr", &hr_packages);
    hooks.app("forms", &[], ferrum_app_forms::register);
    hooks.own("forms", &["forms".to_string()]);
    let mail = Arc::new(TestMailer::default());
    let settings = KernelSettings { public_url: Some("https://ferrum.test".into()), ..Default::default() };
    let k = Kernel::boot(db, Catalog::from_packages(packages).expect("catalog"), hooks, settings, Some(mail.clone())).await.expect("boot");
    ferrum_domain::maintenance(&k).await.expect("maintenance");

    let u = workspace(&k, "hrpulse", &["hr", "forms", "hr_forms"], mail.clone()).await;
    let people = staff(&u).await;
    let form = u.survey("Pulse", true, "department", true).await;
    a_cycle_invites_every_active_employee_once(&u, form).await;
    results_show_only_groups_of_five(&u, form, &people).await;
    nothing_in_hr_names_who_answered(&u, &people).await;
    a_form_that_is_not_anonymous_is_refused(&u).await;
    an_unpublished_form_is_refused(&u).await;
    a_form_without_the_department_group_is_refused(&u).await;
    a_person_without_write_cannot_send(&u, form).await;
    a_sent_cycle_keeps_its_form(&u, form).await;
    without_forms_the_connector_is_left_out(&k, mail).await;
}

async fn workspace(k: &Arc<Kernel>, slug: &str, packages: &[&str], mail: Arc<TestMailer>) -> U {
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
    let mut u = U { k: k.clone(), admin, tenant, company: Uuid::nil(), mail };
    let inr = u.one("Currency", json!({"code": "INR"})).await;
    u.company = uid(&u.insert("Company", json!({"company_name": "Pulse Ltd", "abbr": "PL", "default_currency": inr["id"]})).await);
    u
}

/// The company's people: Sales 5 and Ops 4 Active with an address, one Left, one Active without any address. The
/// addresses and employee ids of the nine.
async fn staff(u: &U) -> Vec<(String, Uuid, &'static str)> {
    let sales = uid(&u.insert("Department", json!({"department_name": "Sales", "company": u.company.to_string()})).await);
    let ops = uid(&u.insert("Department", json!({"department_name": "Ops", "company": u.company.to_string()})).await);
    let mut out = Vec::new();
    for i in 0..9 {
        let (dept, name) = if i < 5 { (sales, "Sales") } else { (ops, "Ops") };
        let email = format!("p{i}@pulse.test");
        let e = u
            .insert(
                "Employee",
                json!({"first_name": format!("P{i}"), "last_name": "Test", "company": u.company.to_string(), "department": dept.to_string(),
                       "date_of_joining": "2024-06-01", "company_email": email}),
            )
            .await;
        out.push((email, uid(&e), name));
    }
    u.insert(
        "Employee",
        json!({"first_name": "Gone", "last_name": "Test", "company": u.company.to_string(), "department": sales.to_string(), "date_of_joining": "2024-06-01",
               "status": "Left", "relieving_date": "2026-01-31", "company_email": "gone@pulse.test"}),
    )
    .await;
    u.insert(
        "Employee",
        json!({"first_name": "Quiet", "last_name": "Test", "company": u.company.to_string(), "department": sales.to_string(), "date_of_joining": "2024-06-01"}),
    )
    .await;
    out
}

/// Nine invited, one without an address; Forms holds nine invitations; a second send is refused, and two sends at once
/// of another cycle make its nine invitations and one refusal.
async fn a_cycle_invites_every_active_employee_once(u: &U, form: Uuid) {
    let cycle = u.cycle("Spring pulse", form).await;
    let said = u.k.run_action(&u.admin, "EngagementCycle", cycle, "send", json!({})).await.expect("sent");
    assert_eq!(said, json!({"invited": 9, "already": 0, "cooling": 0, "without_address": 1}));
    let event = format!("engagement:{cycle}");
    assert_eq!(u.count("select count(*) from e_form_invitation where tenant_id = $1 and event_key = $2", &event).await, 9);
    let c = u.get("EngagementCycle", cycle).await;
    assert_eq!((c["status"].clone(), c["invited"].clone()), (json!("Sent"), json!(9)));
    assert!(u.k.run_action(&u.admin, "EngagementCycle", cycle, "send", json!({})).await.is_err(), "this cycle was sent already");
    assert_eq!(u.count("select count(*) from e_form_invitation where tenant_id = $1 and event_key = $2", &event).await, 9, "nobody asked twice");

    // Two sends at once: the row lock lets one through; the other finds it sent.
    let again = u.cycle("Autumn pulse", form).await;
    let go = || {
        let (k, admin) = (u.k.clone(), u.admin.clone());
        tokio::spawn(async move { k.run_action(&admin, "EngagementCycle", again, "send", json!({})).await })
    };
    let (a, b) = (go(), go());
    let (a, b) = (a.await.unwrap(), b.await.unwrap());
    assert_eq!([&a, &b].iter().filter(|r| r.is_ok()).count(), 1, "{a:?} {b:?}");
    let refused = [a, b].into_iter().find_map(Result::err).unwrap().to_string();
    assert!(refused.contains("sent already") || refused.contains("not available"), "{refused}");
    let event = format!("engagement:{again}");
    assert_eq!(u.count("select count(*) from e_form_invitation where tenant_id = $1 and event_key = $2", &event).await, 9, "nine, not eighteen");
}

/// Everyone answers through their link: Sales (five) shows, Ops (four) does not.
async fn results_show_only_groups_of_five(u: &U, form: Uuid, people: &[(String, Uuid, &'static str)]) {
    u.drain().await;
    let slug = u.get("Form", form).await["slug"].as_str().unwrap().to_string();
    for (i, (email, _, _)) in people.iter().enumerate() {
        u.answer(email, &slug, 3 + (i as i64 % 3)).await;
    }
    let cycle = uid(&u.one("EngagementCycle", json!({"cycle_name": "Spring pulse"})).await);
    let dept = |name: &str| u.one("Department", json!({"department_name": name}));
    let sales = dept("Sales").await;
    let out = u.k.run_action(&u.admin, "EngagementCycle", cycle, "results", json!({"department": sales["id"]})).await.expect("Sales");
    assert_eq!((out["responses"].clone(), out["suppressed"].clone()), (json!(5), json!(false)), "{out}");
    let ops = dept("Ops").await;
    let out = u.k.run_action(&u.admin, "EngagementCycle", cycle, "results", json!({"department": ops["id"]})).await.expect("Ops");
    assert_eq!((out["suppressed"].clone(), out["responses"].clone()), (json!(true), Value::Null), "{out}");
}

/// HR keeps no address, sign-in or employee id of anyone asked, in the cycle, its audit or its events; Forms was given an
/// address and the department alone.
async fn nothing_in_hr_names_who_answered(u: &U, people: &[(String, Uuid, &'static str)]) {
    let cycles = u.text("select coalesce(string_agg(to_jsonb(c)::text, ' '), '') from e_engagement_cycle c where tenant_id = $1 and $2::text = ''", "").await;
    let audit = u.text("select coalesce(string_agg(diff::text, ' '), '') from audit_event where tenant_id = $1 and entity = $2", "EngagementCycle").await;
    let events = u.text("select coalesce(string_agg(payload::text, ' '), '') from outbox where tenant_id = $1 and entity = $2", "EngagementCycle").await;
    for (email, employee, _) in people {
        for (what, text) in [("the cycles", &cycles), ("their audit", &audit), ("their events", &events)] {
            assert!(!text.contains(email.as_str()) && !text.contains(&employee.to_string()), "{what} name {email}: {text}");
        }
    }
    let given = u
        .text(
            "select string_agg(distinct coalesce(recipient_user, '') || '|' || coalesce(recipient_name, '') || '|' || coalesce(subject_entity, '') || '|' || coalesce(subject_id, ''), ',') \
             from e_form_invitation where tenant_id = $1 and event_key like $2",
            "engagement:%",
        )
        .await;
    assert_eq!(given, "|||", "no user, name or record about the person: {given}");
}

/// A cycle on a form of `title` refuses to send with `words`.
async fn refused_form(u: &U, title: &str, anonymous: bool, groups: &str, publish: bool, words: &str) {
    let f = u.survey(title, anonymous, groups, publish).await;
    let c = u.cycle(title, f).await;
    let e = u.k.run_action(&u.admin, "EngagementCycle", c, "send", json!({})).await.expect_err(title).to_string();
    assert!(e.contains(words), "{title}: {e}");
}

async fn a_form_that_is_not_anonymous_is_refused(u: &U) {
    refused_form(u, "Named", false, "department", true, "an engagement survey is anonymous: tick Anonymous on the form").await;
}

async fn an_unpublished_form_is_refused(u: &U) {
    refused_form(u, "Unpublished", true, "department", false, "publish the form first").await;
}

async fn a_form_without_the_department_group_is_refused(u: &U) {
    refused_form(u, "Ungrouped", true, "location", true, "add department to the form's group fields, so results can be read by department").await;
}

/// An HR User sends nothing; they read results only where Forms lets them read the form.
async fn a_person_without_write_cannot_send(u: &U, form: Uuid) {
    let clerk = u.user("clerk@hrpulse.test", &["HR User"]).await;
    let fresh = u.cycle("Clerk's", form).await;
    let r = u.k.run_action(&clerk, "EngagementCycle", fresh, "send", json!({})).await;
    assert!(matches!(r, Err(Error::Forbidden(_))), "{r:?}");
    let sent = uid(&u.one("EngagementCycle", json!({"cycle_name": "Spring pulse"})).await);
    let r = u.k.run_action(&clerk, "EngagementCycle", sent, "results", json!({})).await;
    assert!(r.is_err(), "the clerk reads no form in Forms: {r:?}");
}

/// A cycle that was sent keeps its form.
async fn a_sent_cycle_keeps_its_form(u: &U, form: Uuid) {
    let sent = uid(&u.one("EngagementCycle", json!({"cycle_name": "Spring pulse"})).await);
    let other = u.survey("Another", true, "department", true).await;
    assert_ne!(other, form);
    let e = u.k.update(&u.admin, "EngagementCycle", sent, obj(json!({"form": other.to_string()})), None).await.expect_err("kept").to_string();
    assert!(e.contains("A cycle that was sent keeps its form and audience"), "{e}");
}

/// A catalog without Forms: `hr_forms` is not there to offer, and HR installs.
async fn without_forms_the_connector_is_left_out(k: &Arc<Kernel>, mail: Arc<TestMailer>) {
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    packages.extend(
        ferrum_app_hr::packages().unwrap().into_iter().filter(|p| !p.manifest.depends.iter().any(|d| ["forms", "sign", "telecom"].contains(&d.as_str()))),
    );
    let catalog = Catalog::from_packages(packages).expect("HR loads without Forms");
    assert!(catalog.package("hr_forms").is_none());
    let u = workspace(k, "hrnoforms", &["hr"], mail).await;
    assert!(u.admin.schema.entity("EngagementCycle").is_none());
}
