//! The People dashboard (S8-A-HR): the package's Studio items install with Studio, and each figure is read with the
//! viewer's own rights. Against a real PostgreSQL (the same database as `hr_it`, reset first: never run the two at once).

use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, HookRegistry, Kernel, KernelSettings, ListQuery};
use ferrum_meta::Catalog;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use uuid::Uuid;

/// HR's connector packages with apps this suite does not load (each has its own suite).
const ELSEWHERE: &[&str] = &["hr_sign", "hr_forms", "hr_telecom"];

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

#[test]
fn hr_items_install() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

/// The ids of a dashboard's items the viewer was given.
fn ids(d: &Value) -> Vec<String> {
    d["items"].as_array().into_iter().flatten().filter_map(|i| i["i"].as_str().map(str::to_string)).collect()
}

fn item<'a>(d: &'a Value, i: &str) -> &'a Value {
    d["items"].as_array().and_then(|a| a.iter().find(|x| x["i"] == i)).unwrap_or_else(|| panic!("no item {i}: {d}"))
}

/// A card's figure (none when it shows nothing).
fn figure(d: &Value, i: &str) -> Decimal {
    let v = &item(d, i)["widget"]["value"];
    v.to_string().trim_matches('"').parse::<Decimal>().unwrap_or_default()
}

/// The figures of a chart's last row (a time series' last bucket).
fn last_bucket(d: &Value, i: &str) -> Vec<Decimal> {
    let w = &item(d, i)["widget"];
    let rows = ["rows", "points", "data"].iter().find_map(|k| w[*k].as_array()).unwrap_or_else(|| panic!("no rows in {w}"));
    let last = rows.last().unwrap_or_else(|| panic!("an empty series: {w}"));
    last.as_object().into_iter().flatten().filter_map(|(_, v)| v.to_string().trim_matches('"').parse::<Decimal>().ok()).collect()
}

async fn scenario() {
    let url = std::env::var("FERRUM_HR_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_hr_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 10, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    packages.extend(ferrum_app_hr::packages().expect("app packages").into_iter().filter(|p| !ELSEWHERE.contains(&p.name())));
    let studio_pkgs = ferrum_studio::packages().expect("studio packages");
    packages.extend(studio_pkgs.clone());
    // install: a bad Studio item fails the catalog here, naming it.
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    hooks.app("erp", &[], ferrum_app_erp::register);
    let hr_packages: Vec<String> =
        ferrum_app_hr::packages().unwrap().iter().map(|p| p.name().to_string()).filter(|p| !ELSEWHERE.contains(&p.as_str())).collect();
    hooks.app("hr", &hr_packages, ferrum_app_hr::register);
    hooks.own("hr", &hr_packages);
    let studio: Vec<String> = studio_pkgs.iter().map(|p| p.name().to_string()).collect();
    hooks.app("studio", &studio, ferrum_studio::register).own("studio", &studio);
    let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
    ferrum_domain::maintenance(&k).await.expect("partitions");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "peopledash".into(),
            name: "People Dash".into(),
            admin_email: "admin@peopledash.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["hr".into(), "studio".into()],
            settings: Some(json!({"fiscal_year_start_month": 4})),
        })
        .await
        .expect("install: the workspace installs the dashboard's items");
    let session = k.login("peopledash", "admin@peopledash.test", "Correct-Horse-9").await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let insert = |ctx: &Ctx, entity: &'static str, v: Value| {
        let (k, ctx) = (k.clone(), ctx.clone());
        async move { k.insert(&ctx, entity, obj(v)).await.unwrap_or_else(|e| panic!("insert {entity}: {e:?}")) }
    };
    let find_one = |entity: &'static str, filters: Value| {
        let (k, admin) = (k.clone(), admin.clone());
        async move {
            let q = ListQuery { filters: ferrum_kernel::query::parse_filters(&filters).unwrap(), ..Default::default() };
            let rows = k.list(&admin, entity, &q).await.unwrap().rows;
            assert_eq!(rows.len(), 1, "{entity} {filters}");
            rows[0].clone()
        }
    };
    let user = |email: &'static str, roles: &'static [&'static str]| {
        let (k, admin) = (k.clone(), admin.clone());
        async move {
            let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
            let id = k.create_user(&admin, email, email, Some("Correct-Horse-9"), &roles, false).await.expect("user");
            k.load_ctx(tenant, id, None, "it".into()).await.expect("ctx")
        }
    };

    // install: the package's dashboard is Studio's, standard, HR's, with its seven items.
    let mine = ferrum_studio::builder::list(&k, &admin, "Dashboard", None, None, Some("hr")).await.expect("list");
    assert_eq!(mine["rows"].as_array().map(|r| r.len()), Some(1), "install: one shipped dashboard: {mine}");
    assert_eq!((mine["rows"][0]["is_standard"].clone(), mine["rows"][0]["package"].clone()), (json!(true), json!("hr")), "{mine}");
    let id: Uuid = mine["rows"][0]["id"].as_str().unwrap().parse().unwrap();
    let people = k.get(&admin, "Dashboard", id, false).await.expect("the dashboard");
    assert_eq!(people["layout"].as_array().map(|l| l.len()), Some(7), "install: seven items: {people:?}");

    // figures: company A with six Active (Sales 4, Ops 2, two joined this month), one Left this month, one approved
    // leave of 2.5 days starting this month.
    let today = admin.today();
    let inr = find_one("Currency", json!({"code": "INR"})).await;
    let a = uid(&insert(&admin, "Company", json!({"company_name": "Alpha", "abbr": "AL", "default_currency": inr["id"]})).await);
    let b = uid(&insert(&admin, "Company", json!({"company_name": "Beta", "abbr": "BE", "default_currency": inr["id"]})).await);
    let sales = uid(&insert(&admin, "Department", json!({"department_name": "Sales", "company": a.to_string()})).await);
    let ops = uid(&insert(&admin, "Department", json!({"department_name": "Ops", "company": a.to_string()})).await);
    let hire = |first: &'static str, dept: Uuid, joined: String, extra: Value| {
        let mut v = obj(json!({"first_name": first, "last_name": "Test", "company": a.to_string(), "department": dept.to_string(), "date_of_joining": joined}));
        v.extend(obj(extra));
        insert(&admin, "Employee", Value::Object(v))
    };
    let early = "2024-06-01".to_string();
    let asha = hire("Asha", sales, today.to_string(), json!({})).await;
    hire("Ben", sales, today.to_string(), json!({})).await;
    hire("Chen", sales, early.clone(), json!({})).await;
    hire("Dev", sales, early.clone(), json!({})).await;
    hire("Esha", ops, early.clone(), json!({})).await;
    hire("Farid", ops, early.clone(), json!({})).await;
    hire("Gita", ops, early.clone(), json!({"status": "Left", "relieving_date": today.to_string()})).await;
    // The leave itself is written as a submitted, approved row: the dashboard reads it, the leave rules are hr_it's.
    let casual = find_one("LeaveType", json!({"leave_type_name": "Casual Leave"})).await;
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    sqlx::query(
        "insert into e_leave_application (tenant_id, id, docstatus, employee, company, department, leave_type, from_date, to_date, posting_date, \
         total_leave_days, status) values ($1, $2, 1, $3, $4, $5, $6, $7, $7, $7, 2.5, 'Approved')",
    )
    .bind(tenant)
    .bind(Uuid::now_v7())
    .bind(uid(&asha))
    .bind(a)
    .bind(sales)
    .bind(uid(&casual))
    .bind(today)
    .execute(&mut *tx)
    .await
    .expect("an approved leave");
    tx.commit().await.unwrap();

    let manager = user("manager@peopledash.test", &["HR Manager", "Studio User"]).await;
    let read = ferrum_studio::builder::dashboard_data(&k, &manager, id, &serde_json::Map::new()).await.expect("the manager opens it");
    let got = ids(&read);
    for i in ["headcount", "joiners", "leavers", "leave", "joined", "left", "departments"] {
        assert!(got.contains(&i.to_string()), "figures: {i} for the manager: {got:?}");
    }
    assert_eq!(figure(&read, "headcount"), Decimal::from(6), "figures: headcount: {read}");
    assert_eq!(figure(&read, "joiners"), Decimal::from(2), "figures: joiners: {read}");
    assert_eq!(figure(&read, "leavers"), Decimal::from(1), "figures: leavers: {read}");
    assert_eq!(figure(&read, "leave"), "2.5".parse::<Decimal>().unwrap(), "figures: leave days: {read}");
    let departments = item(&read, "departments")["widget"].to_string();
    assert!(departments.contains("Sales") && departments.contains("Ops"), "figures: by department: {departments}");
    assert!(last_bucket(&read, "joined").contains(&Decimal::from(2)), "figures: this month's joiners: {read}");

    // filter: Sales alone.
    let only = ferrum_studio::builder::dashboard_data(&k, &manager, id, &obj(json!({"department": sales.to_string()}))).await.expect("filtered");
    assert_eq!(figure(&only, "headcount"), Decimal::from(4), "filter: Sales: {only}");

    // narrower rights: an HR User scoped to Beta (no employees) counts none.
    let clerk = user("clerk@peopledash.test", &["HR User", "Studio User"]).await;
    k.set_user_scopes(&admin, clerk.user, "Company", &[b], None).await.expect("scope");
    let clerk = k.load_ctx(tenant, clerk.user, None, "it".into()).await.unwrap();
    let theirs = ferrum_studio::builder::dashboard_data(&k, &clerk, id, &serde_json::Map::new()).await.expect("they open it");
    assert_eq!(figure(&theirs, "headcount"), Decimal::ZERO, "narrower rights: Beta has no employee: {theirs}");
    // A person with the Employee role only is not shown the dashboard at all.
    let staff = user("staff@peopledash.test", &["Employee", "Studio User"]).await;
    let none = ferrum_studio::builder::dashboard_data(&k, &staff, id, &serde_json::Map::new()).await;
    assert!(none.is_err() && format!("{none:?}").contains("NotFound"), "{none:?}");
    // Someone given the dashboard who reads no leave application is not shown the leave card: left out, never a zero.
    let outsider = user("books@peopledash.test", &["Studio User"]).await;
    k.update(&admin, "Dashboard", id, obj(json!({"sharing": "everyone"})), None).await.expect("shared with everyone");
    let seen = ferrum_studio::builder::dashboard_data(&k, &outsider, id, &serde_json::Map::new()).await.expect("they open it");
    assert!(!ids(&seen).contains(&"leave".to_string()), "narrower rights: the leave card left out: {:?}", ids(&seen));
}
