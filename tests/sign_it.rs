//! An offer letter and a new hire's documents sent for signature through the real Sign (`ferrum-app-sign`, package
//! `hr_sign`) against a real PostgreSQL (`FERRUM_HR_TEST_DATABASE_URL`, reset first: never beside another HR suite) with
//! a stand-in PDF service. Sign's own sealing is Sign's tests': here Sign's end of a request is what it writes (the
//! request's record and its `sign.request_*` event), as CRM's suite does.

use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, ListQuery};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

const PASSWORD: &str = "Correct-Horse-9";

/// HR's connector packages with apps this suite does not load.
const ELSEWHERE: &[&str] = &["hr_forms", "hr_telecom"];

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}
fn uid(doc: &Doc) -> Uuid {
    doc["id"].as_str().unwrap().parse().unwrap()
}
fn file_of(v: &Value) -> Uuid {
    v.as_str().and_then(|u| u.rsplit('/').next()).and_then(|f| f.parse().ok()).unwrap_or_else(|| panic!("not a /files path: {v}"))
}

/// A PDF service standing in for Gotenberg: every page it is sent comes back as a two-page PDF.
async fn fake_pdf_renderer() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let n = sock.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                if buf.len() >= end + 4 + len {
                    break;
                }
            }
            let body = pdf("Offer letter", 2);
            let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&body).await;
        }
    });
    format!("http://{addr}")
}

/// A PDF of `pages` letter-size pages.
fn pdf(label: &str, pages: i64) -> Vec<u8> {
    use lopdf::{Dictionary, Document, Object, Stream};
    let mut doc = Document::with_version("1.7");
    let pages_id = doc.new_object_id();
    let mut kids = vec![];
    for i in 0..pages {
        let content = doc.add_object(Stream::new(Dictionary::new(), format!("BT 72 720 Td ({label}, page {}) Tj ET", i + 1).into_bytes()));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", pages_id);
        page.set("Contents", content);
        page.set("MediaBox", vec![Object::Integer(0), Object::Integer(0), Object::Integer(612), Object::Integer(792)]);
        kids.push(Object::Reference(doc.add_object(page)));
    }
    let mut tree = Dictionary::new();
    tree.set("Type", Object::Name(b"Pages".to_vec()));
    tree.set("Count", pages);
    tree.set("Kids", kids);
    doc.objects.insert(pages_id, Object::Dictionary(tree));
    let mut catalog = Dictionary::new();
    catalog.set("Type", Object::Name(b"Catalog".to_vec()));
    catalog.set("Pages", pages_id);
    let catalog = doc.add_object(catalog);
    doc.trailer.set("Root", catalog);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

/// An in-memory object store standing in for S3.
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

struct U {
    k: Arc<Kernel>,
    ctx: Ctx,
    tenant: Uuid,
    company: Value,
    slug: String,
}

impl U {
    async fn insert(&self, entity: &str, v: Value) -> Doc {
        self.k.insert(&self.ctx, entity, obj(v)).await.unwrap_or_else(|e| panic!("insert {entity}: {e:?}"))
    }
    async fn get(&self, entity: &str, id: Uuid) -> Doc {
        self.k.get(&self.ctx, entity, id, false).await.unwrap_or_else(|e| panic!("get {entity}: {e:?}"))
    }
    async fn one(&self, entity: &str, filters: Value) -> Doc {
        let q = ListQuery { filters: ferrum_kernel::query::parse_filters(&filters).unwrap(), limit: Some(500), ..Default::default() };
        let rows = self.k.list(&self.ctx, entity, &q).await.unwrap_or_else(|e| panic!("list {entity}: {e:?}")).rows;
        assert_eq!(rows.len(), 1, "{entity} {filters}");
        rows[0].clone()
    }
    async fn count(&self, sql: &'static str, bind: impl ToString) -> i64 {
        let mut tx = self.k.db.system_tx().await.unwrap();
        sqlx::query_scalar(sql).bind(self.tenant).bind(bind.to_string()).fetch_one(&mut *tx).await.unwrap()
    }
    async fn user(&self, email: &str, roles: &[&str]) -> Ctx {
        let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
        let id = self.k.create_user(&self.ctx, email, email, Some(PASSWORD), &roles, false).await.unwrap_or_else(|e| panic!("user {email}: {e:?}"));
        self.k.load_ctx(self.tenant, id, None, "it".into()).await.expect("user ctx")
    }
    /// A submitted offer, Awaiting Response, to an applicant with `email`.
    async fn offer(&self, name: &str, email: &str) -> Uuid {
        let eng = self.one("Designation", json!({"designation_name": "Engineer"})).await;
        let applicant = self.insert("JobApplicant", json!({"applicant_name": name, "email_id": email})).await;
        let offer = self
            .insert("JobOffer", json!({"job_applicant": applicant["id"], "company": self.company, "designation": eng["id"], "offer_date": "2026-10-10"}))
            .await;
        let done = self.k.submit(&self.ctx, "JobOffer", uid(&offer), None).await.expect("submit the offer");
        assert_eq!(done["status"], json!("Awaiting Response"));
        uid(&done)
    }
    async fn send(&self, entity: &str, id: Uuid, action: &str, params: Value) -> Result<Value, Error> {
        self.k.run_action(&self.ctx, entity, id, action, params).await
    }
    /// What Sign does when a request ends: the request's own record (and for a signature its sealed PDF, kept with Sign's
    /// records) and the event a caller hears it by.
    async fn sign_ends(&self, request: Uuid, entity: &str, record: Uuid, status: &str, reason: Option<&str>) -> Option<Uuid> {
        let system = Ctx::system(self.tenant, self.k.registry.schema(self.tenant).await.unwrap());
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        let mut sealed = None;
        let mut values = json!({"status": status});
        if status == "Completed" {
            let made = self.k.store_file(&system, Some(("SignRequest", request)), "sealed.pdf", "application/pdf", &pdf("Sealed", 3)).await.unwrap();
            sealed = Some(made["url"].clone());
            values =
                json!({"status": status, "sealed_document": made["url"], "sealed_sha256": "0".repeat(64), "completed_at": chrono::Utc::now().to_rfc3339()});
        }
        self.k.set_values_tx(&system, &mut tx, "SignRequest", request, obj(values)).await.unwrap();
        let topic = format!("sign.request_{}", status.to_lowercase());
        let mut payload = json!({"request": request.to_string(), "number": "SIGN-1", "status": status, "reference_entity": entity,
                                 "reference_id": record.to_string(), "sealed_document": sealed, "documents": []});
        if let Some(reason) = reason {
            payload["reason"] = json!(reason);
        }
        ferrum_kernel::outbox::enqueue(&mut tx, self.tenant, &topic, Some("SignRequest"), Some(request), payload).await.unwrap();
        tx.commit().await.unwrap();
        while self.k.dispatch_outbox_once().await.expect("dispatch") > 0 {}
        sealed.map(|s| file_of(&s))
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

#[test]
fn hr_beside_the_real_sign() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url = std::env::var("FERRUM_HR_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_hr_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 10, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    packages.extend(ferrum_app_hr::packages().expect("HR's packages").into_iter().filter(|p| !ELSEWHERE.contains(&p.name())));
    packages.extend(ferrum_app_sign::packages().expect("Sign's packages"));
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    hooks.app("erp", &[], ferrum_app_erp::register);
    let hr_packages: Vec<String> =
        ferrum_app_hr::packages().unwrap().iter().map(|p| p.name().to_string()).filter(|p| !ELSEWHERE.contains(&p.as_str())).collect();
    hooks.app("hr", &hr_packages, ferrum_app_hr::register);
    hooks.own("hr", &hr_packages);
    let sign_packages: Vec<String> = ferrum_app_sign::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("sign", &sign_packages, ferrum_app_sign::register);
    hooks.own("sign", &sign_packages);
    let settings = KernelSettings { public_url: Some("https://ferrum.test".into()), pdf_url: Some(fake_pdf_renderer().await), ..Default::default() };
    let k = Kernel::boot(db, Catalog::from_packages(packages).expect("catalog"), hooks, settings, None).await.expect("boot");
    k.set_file_store(Arc::new(MemFiles::default()));
    ferrum_domain::maintenance(&k).await.expect("maintenance");

    let u = workspace(&k, "hrsign", &["hr", "sign", "hr_sign"]).await;
    u.insert("SignSettings", json!({"sender_name": "Hires Ltd"})).await;
    let asha = u.offer("Asha Rao", "asha@mail.test").await;
    an_offer_goes_for_signature(&u, asha).await;
    a_repeat_sends_one_request(&u, asha).await;
    a_signed_offer_is_accepted(&u, asha).await;
    let ravi = u.offer("Ravi Das", "ravi@mail.test").await;
    let first = a_declined_offer_may_be_sent_again(&u, ravi).await;
    an_event_of_an_earlier_request_changes_nothing(&u, ravi, first).await;
    onboarding_documents_in_one_request(&u, asha).await;
    a_person_without_submit_cannot_send(&u).await;
    let plain = workspace(&k, "hrplain", &["hr"]).await;
    without_sign_the_buttons_are_absent(&plain).await;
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
    let ctx = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    // The package's default approval of offers is switched off: offers are submitted straight away here.
    let off: Vec<ferrum_kernel::customize::NewCustomization> =
        vec![serde_json::from_value(json!({"entity": "JobOffer", "op": {"op": "set_approval", "on": "submit", "approval": null}})).unwrap()];
    k.batch_customizations(&ctx, off, false).await.map_err(|e| e.1).expect("approvals off");
    let ctx = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let mut u = U { k: k.clone(), ctx, tenant, company: Value::Null, slug: slug.to_string() };
    let inr = u.one("Currency", json!({"code": "INR"})).await;
    u.company = u.insert("Company", json!({"company_name": "Hires Ltd", "abbr": "HL", "default_currency": inr["id"]})).await["id"].clone();
    u.insert("Designation", json!({"designation_name": "Engineer"})).await;
    u
}

/// One request for the offer, to the applicant, with the offer letter made then (its digest given to Sign); the offer is
/// out, and its button's condition is false.
async fn an_offer_goes_for_signature(u: &U, offer: Uuid) {
    let said = u.send("JobOffer", offer, "send_for_signature", json!({})).await.expect("sent for signature");
    let request = said["sign_request"].as_str().unwrap().parse::<Uuid>().unwrap();
    let o = u.get("JobOffer", offer).await;
    assert_eq!((o["hrs_signature_status"].clone(), o["hrs_sign_request"].clone()), (json!("Out for Signature"), json!(request.to_string())));
    let r = u.get("SignRequest", request).await;
    assert_eq!((r["reference_entity"].clone(), r["reference_id"].clone()), (json!("JobOffer"), json!(offer.to_string())));
    assert_eq!(r["signers"][0]["email"], json!("asha@mail.test"), "to the applicant's own address");
    let sha = r["source_sha256"].as_str().expect("the digest it was made with").to_string();
    let stored: String = {
        let mut tx = u.k.db.system_tx().await.unwrap();
        sqlx::query_scalar("select sha256 from file_object where tenant_id = $1 and id = $2")
            .bind(u.tenant)
            .bind(file_of(&r["document"]))
            .fetch_one(&mut *tx)
            .await
            .unwrap()
    };
    assert_eq!(sha, stored, "what is signed is what was made");
    let again = u.send("JobOffer", offer, "send_for_signature", json!({})).await.expect_err("not while it is out").to_string();
    assert!(again.contains("not available"), "the button's condition is false: {again}");
}

/// The same gate key twice (the offer put back as a press that read it before the first committed would find it): one
/// request, the second press answered with the first.
async fn a_repeat_sends_one_request(u: &U, offer: Uuid) {
    let first = u.get("JobOffer", offer).await["hrs_sign_request"].clone();
    let mut tx = u.k.db.system_tx().await.unwrap();
    sqlx::query("update e_job_offer set hrs_sign_request = null, hrs_signature_status = null where tenant_id = $1 and id = $2")
        .bind(u.tenant)
        .bind(offer)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let said = u.send("JobOffer", offer, "send_for_signature", json!({})).await.expect("answered again");
    assert_eq!(said["sign_request"], first, "the first request, repeated");
    assert_eq!(u.count("select count(*) from e_sign_request where tenant_id = $1 and reference_id = $2", offer).await, 1, "one request");
    let key = format!("hr:offer-sign:{offer}:first");
    assert_eq!(
        u.count("select count(*) from logic_effect where tenant_id = $1 and capability = 'sign.sign_request.create' and effect_key = $2", &key).await,
        1
    );
}

/// Signed: the offer keeps a copy of the sealed PDF and is Accepted, its applicant too; the event again changes nothing.
async fn a_signed_offer_is_accepted(u: &U, offer: Uuid) {
    let request = u.get("JobOffer", offer).await["hrs_sign_request"].as_str().unwrap().parse::<Uuid>().unwrap();
    let sealed = u.sign_ends(request, "JobOffer", offer, "Completed", None).await.expect("sealed");
    let o = u.get("JobOffer", offer).await;
    assert_eq!((o["hrs_signature_status"].clone(), o["status"].clone()), (json!("Signed"), json!("Accepted")), "{o:?}");
    let copy = file_of(&o["hrs_signed_offer"]);
    assert_ne!(copy, sealed, "a copy of the offer's own");
    assert_eq!(u.count("select count(*) from file_object where tenant_id = $1 and entity = 'JobOffer' and id::text = $2", copy).await, 1);
    assert_eq!(u.get("JobApplicant", o["job_applicant"].as_str().unwrap().parse().unwrap()).await["status"], json!("Accepted"), "as Accept sets it");
    let version = o["version"].clone();
    u.sign_ends(request, "JobOffer", offer, "Completed", None).await;
    let o = u.get("JobOffer", offer).await;
    assert_eq!((o["version"].clone(), file_of(&o["hrs_signed_offer"])), (version, copy), "the event again changes nothing");
}

/// Declined with a reason: the offer says so, still awaits its answer, and a second press makes a second request whose
/// key names the first.
async fn a_declined_offer_may_be_sent_again(u: &U, offer: Uuid) -> Uuid {
    let first = u.send("JobOffer", offer, "send_for_signature", json!({})).await.unwrap()["sign_request"].as_str().unwrap().parse::<Uuid>().unwrap();
    u.sign_ends(first, "JobOffer", offer, "Declined", Some("salary")).await;
    let o = u.get("JobOffer", offer).await;
    assert_eq!(
        (o["hrs_signature_status"].clone(), o["hrs_signature_note"].clone(), o["status"].clone()),
        (json!("Declined"), json!("The applicant declined to sign: salary"), json!("Awaiting Response"))
    );
    let second =
        u.send("JobOffer", offer, "send_for_signature", json!({})).await.expect("sent again")["sign_request"].as_str().unwrap().parse::<Uuid>().unwrap();
    assert_ne!(second, first);
    let key = format!("hr:offer-sign:{offer}:{first}");
    assert_eq!(
        u.count("select count(*) from logic_effect where tenant_id = $1 and capability = 'sign.sign_request.create' and effect_key = $2", &key).await,
        1
    );
    assert_eq!(u.count("select count(*) from e_sign_request where tenant_id = $1 and reference_id = $2", offer).await, 2);
    first
}

/// The first request completes after the second was sent: the offer waits on the second and stays out.
async fn an_event_of_an_earlier_request_changes_nothing(u: &U, offer: Uuid, first: Uuid) {
    u.sign_ends(first, "JobOffer", offer, "Completed", None).await;
    let o = u.get("JobOffer", offer).await;
    assert_eq!(
        (o["hrs_signature_status"].clone(), o["status"].clone(), o["hrs_signed_offer"].clone()),
        (json!("Out for Signature"), json!("Awaiting Response"), Value::Null),
        "{o:?}"
    );
}

/// The onboarding's pack goes as one request, to the offer's applicant; signed, the onboarding keeps it.
async fn onboarding_documents_in_one_request(u: &U, offer: Uuid) {
    let o = u.get("JobOffer", offer).await;
    let onboarding = u
        .insert(
            "EmployeeOnboarding",
            json!({"employee_name": "Asha Rao", "company": u.company, "job_offer": offer.to_string(), "job_applicant": o["job_applicant"]}),
        )
        .await;
    let id = uid(&onboarding);
    let system = Ctx::system(u.tenant, u.k.registry.schema(u.tenant).await.unwrap());
    let pack = u.k.store_file(&system, Some(("EmployeeOnboarding", id)), "pack.pdf", "application/pdf", &pdf("Contract and policies", 4)).await.unwrap();
    u.k.update(&u.ctx, "EmployeeOnboarding", id, obj(json!({"hrs_pack": pack["url"]})), None).await.expect("the pack attached");
    let said = u.send("EmployeeOnboarding", id, "send_pack_for_signature", json!({})).await.expect("sent");
    let request = said["sign_request"].as_str().unwrap().parse::<Uuid>().unwrap();
    let r = u.get("SignRequest", request).await;
    assert_eq!((r["document"].clone(), r["signers"][0]["email"].clone()), (pack["url"].clone(), json!("asha@mail.test")), "the pack, to the applicant");
    assert_eq!(u.count("select count(*) from e_sign_request where tenant_id = $1 and reference_id = $2", id).await, 1, "one request");
    u.sign_ends(request, "EmployeeOnboarding", id, "Completed", None).await;
    let b = u.get("EmployeeOnboarding", id).await;
    assert_eq!(b["hrs_signature_status"], json!("Signed"));
    assert!(b["hrs_signed_pack"].is_string(), "{b:?}");
}

/// Someone who may change offers but not submit them is refused; an employee does not reach the offer at all.
async fn a_person_without_submit_cannot_send(u: &U) {
    let offer = u.offer("Kiran Rao", "kiran@mail.test").await;
    for (entity, rule) in
        [("JobOffer", json!({"entity": "JobOffer", "read": true, "write": true})), ("JobApplicant", json!({"entity": "JobApplicant", "read": true}))]
    {
        let p: ferrum_meta::PermissionDef = serde_json::from_value(rule).unwrap();
        u.k.set_role_permission(&u.ctx, "Recruiter", &p).await.unwrap_or_else(|e| panic!("role on {entity}: {e:?}"));
    }
    let recruiter = u.user(&format!("recruiter@{}.test", u.slug), &["Recruiter"]).await;
    let r = u.k.run_action(&recruiter, "JobOffer", offer, "send_for_signature", json!({})).await;
    assert!(matches!(r, Err(Error::Forbidden(_))), "{r:?}");
    let staff = u.user(&format!("staff@{}.test", u.slug), &["Employee"]).await;
    let r = u.k.run_action(&staff, "JobOffer", offer, "send_for_signature", json!({})).await;
    assert!(matches!(r, Err(Error::NotFound(_))), "{r:?}");
    assert_eq!(u.count("select count(*) from e_sign_request where tenant_id = $1 and reference_id = $2", offer).await, 0);
}

/// Without the package there is no button and no field.
async fn without_sign_the_buttons_are_absent(u: &U) {
    let schema = u.k.registry.schema(u.tenant).await.unwrap();
    let offer = schema.entity("JobOffer").expect("JobOffer");
    assert!(!offer.def.actions.iter().any(|a| a.name == "send_for_signature"));
    assert!(!offer.def.fields.iter().any(|f| f.name == "hrs_signature_status"));
    let onboarding = schema.entity("EmployeeOnboarding").expect("EmployeeOnboarding");
    assert!(!onboarding.def.actions.iter().any(|a| a.name == "send_pack_for_signature"));
}
