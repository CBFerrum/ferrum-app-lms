//! Learn's operations anyone may call (LMS-API-1), through the platform's gate as a visitor: a published public course's
//! list and outline, a free-preview lesson, and the check of a certificate's code. Against a real PostgreSQL
//! (`FERRUM_LMS_TEST_DATABASE_URL`, reset first), as `lms_it`.

use ferrum_kernel::capability::Invocation;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, Made, PermSet};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const PW: &str = "Correct-Horse-9";
static DB: Mutex<()> = Mutex::new(());

struct T {
    k: Arc<Kernel>,
    tenant: Uuid,
    admin: Ctx,
}

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn uid(d: &Doc) -> Uuid {
    d["id"].as_str().unwrap().parse().unwrap()
}

fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() });
}

fn opener(url: &str) -> ferrum_kernel::vault::Opener {
    ferrum_kernel::vault::Opener {
        database_url: url.to_string(),
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    }
}

/// A fresh workspace with Learn (its connectors left out), as `lms_it` boots one.
async fn boot(slug: &str) -> T {
    let url = std::env::var("FERRUM_LMS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_lms_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 16, ..Default::default() }).await.expect("connect");
    loop {
        let names: Vec<String> =
            sqlx::query_scalar("select quote_ident(tablename) from pg_tables where schemaname = 'public' limit 40").fetch_all(&db.pool).await.expect("tables");
        if names.is_empty() {
            break;
        }
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("drop table if exists {} cascade", names.join(", ")))).execute(&db.pool).await.expect("drop tables");
    }
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(
        ferrum_app_lms::packages()
            .expect("app packages")
            .into_iter()
            .filter(|p| !["lms_payments", "lms_hr", "lms_forms", "lms_subscriptions"].contains(&p.name())),
    );
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    let lms: Vec<String> = ferrum_app_lms::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("lms", &lms, ferrum_app_lms::register);
    hooks.own("lms", &lms);
    let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
    ferrum_domain::maintenance(&k).await.expect("domain maintenance");
    let tenant = k
        .create_tenant(NewTenant {
            slug: slug.into(),
            name: "Acme Works".into(),
            admin_email: format!("admin@{slug}.test"),
            admin_password: PW.into(),
            admin_name: None,
            packages: vec!["lms".into()],
            settings: Some(json!({"timezone": "Europe/Berlin"})),
        })
        .await
        .expect("tenant");
    let session = k.login(slug, &format!("admin@{slug}.test"), PW).await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    T { k, tenant, admin }
}

/// A visitor: no person, no role, outside the workspace, made by a program. The platform's doors build this context with
/// `Kernel::client_ctx` (A11 2.6) once they land; until then it is made here by hand, as that function will make it.
async fn anyone(t: &T) -> Ctx {
    let mut c = Ctx::system(t.tenant, t.k.registry.schema(t.tenant).await.unwrap());
    c.is_system = false;
    c.is_admin = false;
    c.outside = true;
    c.made = Made::Key;
    c.email = String::new();
    c.full_name = String::new();
    c.perms = Arc::new(PermSet::default());
    c
}

impl T {
    async fn insert(&self, entity: &str, v: Value) -> Doc {
        self.k.insert(&self.admin, entity, obj(v)).await.unwrap_or_else(|e| panic!("insert {entity}: {e:?}"))
    }
    /// A course with one chapter of `lessons` (title, free preview), its fields `extra`, published unless `extra` says.
    async fn course(&self, title: &str, lessons: &[(&str, bool)], extra: Value) -> (Uuid, Vec<Uuid>) {
        let mut c = json!({"title": title, "instructors": [{"instructor": self.admin.email}], "status": "Draft"});
        c.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
        let status = c["status"].clone();
        c["status"] = json!("Draft");
        let course = uid(&self.insert("LmsCourse", c).await);
        let ch = uid(&self.insert("LmsChapter", json!({"course": course.to_string(), "title": "Main"})).await);
        let mut ids = vec![];
        for (name, preview) in lessons {
            ids.push(uid(&self
                .insert(
                    "LmsLesson",
                    json!({"chapter": ch.to_string(), "title": name, "lesson_type": "Article", "content": format!("Body of {name}"), "is_preview": preview}),
                )
                .await));
        }
        if status != json!("Draft") {
            self.k.update(&self.admin, "LmsCourse", course, obj(json!({"status": status})), None).await.expect("published");
        }
        (course, ids)
    }
    async fn call(&self, who: &Ctx, capability: &str, input: Value) -> Result<Value, Error> {
        Ok(self.k.invoke(who, Invocation::new(capability, input)).await?.result)
    }
}

fn keys_in(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                out.push(k.clone());
                keys_in(x, out);
            }
        }
        Value::Array(a) => a.iter().for_each(|x| keys_in(x, out)),
        _ => {}
    }
}

#[test]
#[ignore = "waits for the platform's anonymous-caller door (A11 API-2), on platform main only at the API landing: run with --ignored then"]
fn preview_only_for_anyone() {
    run(preview());
}

async fn preview() {
    let t = boot("preview").await;
    let visitor = anyone(&t).await;
    let (_, open) = t.course("Open Rust", &[("Hello", true), ("Ownership", false)], json!({"status": "Published", "visibility": "Public"})).await;
    let (_, draft) = t.course("Draft Rust", &[("Draft hello", true)], json!({"visibility": "Public"})).await;
    let shown = t.call(&visitor, "lms.lms_lesson.preview", json!({"id": open[0]})).await.expect("a free preview");
    assert_eq!(shown, json!({"title": "Hello", "lesson_type": "Article", "body": "Body of Hello", "video": null}));
    let ordinary = t.call(&visitor, "lms.lms_lesson.preview", json!({"id": open[1]})).await;
    assert_eq!(ordinary.map_err(|e| e.code()).unwrap_err(), "not_found", "an ordinary lesson of the same course");
    let unpublished = t.call(&visitor, "lms.lms_lesson.preview", json!({"id": draft[0]})).await;
    assert_eq!(unpublished.map_err(|e| e.code()).unwrap_err(), "not_found", "a preview lesson of a Draft course");
}

#[test]
#[ignore = "waits for the platform's anonymous-caller door (A11 API-2), on platform main only at the API landing: run with --ignored then"]
fn the_outline_shows_titles_never_content() {
    run(outline());
}

async fn outline() {
    let t = boot("outline").await;
    let visitor = anyone(&t).await;
    let (open, _) = t.course("Open Rust", &[("Hello", true), ("Ownership", false)], json!({"status": "Published", "visibility": "Public"})).await;
    let (members, _) = t.course("Members Rust", &[("Inside", false)], json!({"status": "Published", "visibility": "Internal"})).await;
    let shown = t.call(&visitor, "lms.lms_course.outline", json!({"id": open})).await.expect("the outline");
    let lessons = shown["chapters"][0]["lessons"].as_array().unwrap();
    assert_eq!(
        lessons.iter().map(|l| (l["title"].as_str().unwrap(), l["preview"].as_bool().unwrap())).collect::<Vec<_>>(),
        [("Hello", true), ("Ownership", false)]
    );
    let mut keys = vec![];
    keys_in(&shown, &mut keys);
    for never in ["body", "video", "file", "content"] {
        assert!(!keys.iter().any(|k| k == never), "the outline carries no {never}: {shown}");
    }
    let hidden = t.call(&visitor, "lms.lms_course.outline", json!({"id": members})).await;
    assert_eq!(hidden.map_err(|e| e.code()).unwrap_err(), "not_found", "a members-only course");
}

#[test]
#[ignore = "waits for the platform's anonymous-caller door (A11 API-2), on platform main only at the API landing: run with --ignored then"]
fn certificate_verify_shows_published_fields_only() {
    run(verify());
}

async fn verify() {
    let t = boot("verify").await;
    let visitor = anyone(&t).await;
    let id = t.k.create_user(&t.admin, "asha@verify.test", "Asha Rao", Some(PW), &["Learner".into()], false).await.expect("user");
    let asha = t.k.load_ctx(t.tenant, id, None, "it".into()).await.expect("ctx");
    let (course, lessons) = t.course("Data Safety", &[("Only", false)], json!({"status": "Published", "issue_certificate": true})).await;
    t.k.run_action(&t.admin, "LmsCourse", course, "enroll_learners", json!({"learners": "asha@verify.test"})).await.expect("enrolled");
    let enrolment = t.k.list(&t.admin, "LmsEnrollment", &Default::default()).await.unwrap().rows.remove(0);
    t.k.run_action(&asha, "LmsEnrollment", uid(&enrolment), "complete_lesson", json!({"lesson": lessons[0].to_string()})).await.expect("done");
    let cert = t.k.list(&t.admin, "LmsCertificate", &Default::default()).await.unwrap().rows.remove(0);
    let code = cert["verification_code"].as_str().unwrap().to_string();

    let ask = |code: String| {
        let (t, visitor) = (&t, visitor.clone());
        async move { t.call(&visitor, "lms.lms_certificate.verify", json!({"params": {"code": code}})).await.expect("an answer") }
    };
    let real = ask(code.clone()).await;
    let mut keys: Vec<String> = real.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["course", "holder", "issued_on", "status", "valid"], "exactly the five keys: {real}");
    assert_eq!((real["valid"].clone(), real["holder"].clone(), real["course"].clone()), (json!(true), json!("Asha Rao"), json!("Data Safety")));
    assert!(!real.to_string().contains('@'), "no address anywhere: {real}");
    let wrong = ask("0000-0000-0000-0000-0000-0000-0000-0000".into()).await;
    assert_eq!(wrong, json!({"valid": false, "holder": null, "course": null, "issued_on": null, "status": null}));
    assert_eq!(ask("x".repeat(65)).await, wrong, "a long code is a wrong code");
    t.k.run_action(&t.admin, "LmsCertificate", uid(&cert), "revoke", json!({"reason": "Issued in error"})).await.expect("revoked");
    let revoked = ask(code).await;
    assert_eq!((revoked["valid"].clone(), revoked["status"].clone()), (json!(false), json!("Revoked")));
}

#[test]
#[ignore = "waits for the platform's anonymous-caller door (A11 API-2), on platform main only at the API landing: run with --ignored then"]
fn the_course_list_for_anyone_holds_only_published_public_courses() {
    run(list());
}

async fn list() {
    let t = boot("courses").await;
    let visitor = anyone(&t).await;
    let (open, _) = t.course("Open Rust", &[("Hello", true)], json!({"status": "Published", "visibility": "Public", "summary": "Start here"})).await;
    t.course("Draft Rust", &[("Draft", false)], json!({"visibility": "Public"})).await;
    t.course("Members Rust", &[("Inside", false)], json!({"status": "Published", "visibility": "Internal"})).await;
    let rows = t.call(&visitor, "lms.lms_course.list", json!({"limit": 48})).await.expect("the list");
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.iter().map(|r| r["id"].as_str().unwrap().to_string()).collect::<Vec<_>>(), [open.to_string()], "only the published public course");
    let declared = ["id", "title", "slug", "summary", "cover_image", "level", "category", "estimated_hours", "published_at"];
    for key in rows[0].as_object().unwrap().keys() {
        assert!(declared.contains(&key.as_str()) || key == "_titles", "{key} is not a declared field");
    }
    assert_eq!(rows[0]["summary"], json!("Start here"));
}
