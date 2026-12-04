//! Learn end to end against a real PostgreSQL (`FERRUM_LMS_TEST_DATABASE_URL`, default
//! `postgres://ferrum:ferrum@localhost:5432/ferrum_lms_test`). The database is reset first.
//!
//! An instructor builds a course — chapters, lessons (an allowlisted video, a PDF, a quiz, an
//! assignment), a question bank and a timed quiz, a cohort whose sessions cross a daylight-saving
//! change. Learners enrol (draft, invitation-only and prerequisite refusals; a cohort's last place
//! raced by concurrent requests), work through lessons, sit the quiz (the attempt limit under
//! concurrency, the server's clock, exact scores, answers revealed only by the quiz's rule and
//! never before submission — checked through every generic-API path a learner has), hand in and
//! resubmit an assignment, and complete the course with one certificate (concurrent last steps)
//! that anyone verifies on the public site. Maintenance closes timed-out attempts, finishes
//! enrolments that course changes completed and reminds a cohort once; dashboards and reports show
//! the exact numbers; a second workspace with the Mail app gets the emails as `Communication`s.

use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, ListQuery, Site, SiteRequest, SiteResponse};
use ferrum_meta::Catalog;
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

const PW: &str = "Correct-Horse-9";
/// Learn's connector packages: each is left out of a catalog unless a test brings the app it connects to.
const CONNECTORS: &[&str] = &["lms_payments", "lms_hr", "lms_forms", "lms_subscriptions"];
const PDF: &[u8] = b"%PDF-1.4\n% Rust cheat sheet\n";

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn n(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn dec(v: &Value) -> Decimal {
    match v {
        Value::String(s) => Decimal::from_str(s).unwrap_or_else(|_| panic!("not a decimal: {s}")),
        Value::Number(x) => Decimal::from_str(&x.to_string()).unwrap(),
        Value::Null => Decimal::ZERO,
        other => panic!("not a decimal: {other}"),
    }
}

fn uid(doc: &Doc) -> Uuid {
    doc["id"].as_str().unwrap().parse().unwrap()
}

fn vid(v: &Value) -> Uuid {
    v.as_str().unwrap_or_else(|| panic!("not an id: {v}")).parse().unwrap()
}

fn err<T: std::fmt::Debug>(r: Result<T, Error>) -> Error {
    r.expect_err("expected the request to be refused")
}

fn field_error<T: std::fmt::Debug>(r: Result<T, Error>, field: &str) -> String {
    match r {
        Err(Error::Validation(f)) => f.iter().find(|x| x.field == field).map(|x| x.message.clone()).unwrap_or_else(|| panic!("no error on {field}: {f:?}")),
        other => panic!("expected a validation error on {field}, got {other:?}"),
    }
}

/// The key an attempt shows an option under.
fn key(attempt: &Value, question: Uuid, text: &str) -> String {
    let row = row(attempt, question);
    let opt = row["options"].as_array().unwrap().iter().find(|o| o["text"] == json!(text)).unwrap_or_else(|| panic!("no option {text}"));
    opt["key"].as_str().unwrap().to_string()
}

fn row(attempt: &Value, question: Uuid) -> &Value {
    attempt["answers"].as_array().unwrap().iter().find(|r| r["question"] == json!(question.to_string())).unwrap_or_else(|| panic!("no row for {question}"))
}

fn texts(v: &Value) -> BTreeSet<String> {
    v.as_array().unwrap_or_else(|| panic!("not a list: {v}")).iter().map(|x| x.as_str().unwrap().to_string()).collect()
}

/// An empty schema. Dropping it whole takes a lock for every table at once, more than the database
/// allows when Comms and ERP are installed beside Learn: tables go in batches.
async fn reset(db: &Db) {
    loop {
        let names: Vec<String> =
            sqlx::query_scalar("select quote_ident(tablename) from pg_tables where schemaname = 'public' limit 40").fetch_all(&db.pool).await.expect("tables");
        if names.is_empty() {
            break;
        }
        let drop = format!("drop table if exists {} cascade", names.join(", "));
        sqlx::raw_sql(sqlx::AssertSqlSafe(drop)).execute(&db.pool).await.expect("drop tables");
    }
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
}

/// Uploaded files in memory (the server gives the kernel S3 or a disk).
struct MemFiles(Mutex<HashMap<String, Vec<u8>>>);

#[async_trait::async_trait]
impl ferrum_kernel::files::FileStore for MemFiles {
    async fn put(&self, key: &str, data: &[u8]) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().insert(key.into(), data.to_vec());
        Ok(())
    }
    async fn get(&self, key: &str) -> ferrum_kernel::Result<Vec<u8>> {
        self.0.lock().unwrap().get(key).cloned().ok_or_else(|| Error::NotFound("file".into()))
    }
    async fn delete(&self, key: &str) -> ferrum_kernel::Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}

/// The Mail app's `Communication`, as far as Learn writes it (the real app delivers it; here the
/// test only checks what Learn queues).
fn mail_double() -> ferrum_meta::Package {
    let mut files = BTreeMap::new();
    files.insert("package.yaml".to_string(), "package: comms\nversion: 0.0.1\nlabel: Mail (test double)\ndepends: [core]\n".to_string());
    files.insert(
        "entities/mail.yaml".to_string(),
        "- name: Communication\n  label: Communication\n  kind: master\n  title_field: subject\n  fields:\n\
         \x20   - {name: subject, type: data, max_length: 998}\n\
         \x20   - {name: channel, type: select, options: [Email, SMS, Chat, Phone, Note, Meeting], default: Email, required: true}\n\
         \x20   - {name: direction, type: select, options: [Sent, Received], default: Sent, required: true}\n\
         \x20   - {name: recipients, type: text}\n\
         \x20   - {name: content, type: text}\n\
         \x20   - {name: text_content, type: text}\n\
         \x20   - {name: reference_entity, type: data}\n\
         \x20   - {name: reference_id, type: data}\n"
            .to_string(),
    );
    ferrum_meta::catalog::load_package_files(&files).expect("mail double")
}

struct T {
    k: Arc<Kernel>,
    tenant: Uuid,
    admin: Ctx,
    site: Arc<dyn Site>,
}

impl T {
    async fn insert(&self, ctx: &Ctx, entity: &str, v: Value) -> Doc {
        self.k.insert(ctx, entity, obj(v)).await.unwrap_or_else(|e| panic!("insert {entity}: {e:?}"))
    }
    async fn try_insert(&self, ctx: &Ctx, entity: &str, v: Value) -> Result<Doc, Error> {
        self.k.insert(ctx, entity, obj(v)).await
    }
    async fn update(&self, ctx: &Ctx, entity: &str, id: Uuid, v: Value) -> Doc {
        self.k.update(ctx, entity, id, obj(v), None).await.unwrap_or_else(|e| panic!("update {entity}: {e:?}"))
    }
    async fn try_update(&self, ctx: &Ctx, entity: &str, id: Uuid, v: Value) -> Result<Doc, Error> {
        self.k.update(ctx, entity, id, obj(v), None).await
    }
    async fn get(&self, entity: &str, id: Uuid) -> Doc {
        self.k.get(&self.admin, entity, id, false).await.unwrap_or_else(|e| panic!("get {entity}: {e:?}"))
    }
    async fn act(&self, ctx: &Ctx, entity: &str, id: Uuid, action: &str, params: Value) -> Value {
        self.k.run_action(ctx, entity, id, action, params).await.unwrap_or_else(|e| panic!("{entity}.{action}: {e:?}"))
    }
    async fn try_act(&self, ctx: &Ctx, entity: &str, id: Uuid, action: &str, params: Value) -> Result<Value, Error> {
        self.k.run_action(ctx, entity, id, action, params).await
    }
    async fn list(&self, ctx: &Ctx, entity: &str, filters: Value) -> Result<Vec<Doc>, Error> {
        let q = ListQuery { filters: ferrum_kernel::query::parse_filters(&filters).unwrap(), limit: Some(500), ..Default::default() };
        Ok(self.k.list(ctx, entity, &q).await?.rows)
    }
    async fn user(&self, email: &str, name: &str, role: &str) -> Ctx {
        let id = self.k.create_user(&self.admin, email, name, Some(PW), &[role.into()], false).await.expect("user");
        self.k.load_ctx(self.tenant, id, None, "it".into()).await.expect("ctx")
    }
    /// A count with `$1` = tenant, `$2` = an id and `$3` = a text.
    async fn count(&self, sql: &str, id: Uuid, text: &str) -> i64 {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string())).bind(self.tenant).bind(id).bind(text).fetch_one(&mut *tx).await.unwrap()
    }
    async fn sql(&self, sql: &str, id: Uuid) {
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(sql.to_string())).bind(self.tenant).bind(id).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    /// In-app notifications of a user whose title starts with `prefix`.
    async fn notes(&self, user: &Ctx, prefix: &str) -> i64 {
        self.count("select count(*) from notification where tenant_id = $1 and user_id = $2 and title like $3 || '%'", user.user, prefix).await
    }
    async fn call(&self, user: Option<&Ctx>, method: &str, path: &str) -> Result<SiteResponse, Error> {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let query: Map<String, Value> =
            query.split('&').filter(|p| !p.is_empty()).filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_string(), json!(v))).collect();
        let req = SiteRequest {
            tenant: self.tenant,
            user: user.cloned(),
            method: method.into(),
            path: path.into(),
            query,
            headers: Map::new(),
            body: vec![],
            client_ip: "203.0.113.9".into(),
        };
        self.site.handle(&self.k, req).await
    }
    /// A request with a body and headers (`?` in `path` starts its query, values taken as they are).
    async fn send(&self, user: &Ctx, method: &str, path: &str, body: &[u8], headers: &[(&str, &str)]) -> Result<SiteResponse, Error> {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let query: Map<String, Value> =
            query.split('&').filter(|p| !p.is_empty()).filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_string(), json!(v))).collect();
        let req = SiteRequest {
            tenant: self.tenant,
            user: Some(user.clone()),
            method: method.into(),
            path: path.into(),
            query,
            headers: headers.iter().map(|(k, v)| (k.to_string(), json!(v))).collect(),
            body: body.to_vec(),
            client_ip: "203.0.113.9".into(),
        };
        self.site.handle(&self.k, req).await
    }
    async fn page(&self, user: Option<&Ctx>, path: &str) -> Value {
        let r = self.call(user, "GET", path).await.unwrap_or_else(|e| panic!("GET {path}: {e:?}"));
        assert_eq!(r.status, 200);
        assert_eq!(r.content_type, "application/json");
        serde_json::from_slice(&r.body).unwrap_or_else(|_| panic!("GET {path}: not JSON"))
    }
    async fn report(&self, ctx: &Ctx, name: &str, params: &[(&str, String)]) -> Value {
        let p: HashMap<String, String> = params.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        ferrum_domain::reports::run(&self.k, ctx, name, &p).await.unwrap_or_else(|e| panic!("report {name}: {e:?}"))
    }
    /// A chapter with lessons (articles unless given) in a course.
    async fn chapter(&self, ctx: &Ctx, course: Uuid, title: &str, lessons: &[Value]) -> (Uuid, Vec<Uuid>) {
        let ch = uid(&self.insert(ctx, "LmsChapter", json!({"course": course, "title": title})).await);
        let mut ids = vec![];
        for l in lessons {
            let mut l = l.as_object().cloned().unwrap();
            l.insert("chapter".into(), json!(ch.to_string()));
            l.entry("lesson_type").or_insert(json!("Article"));
            ids.push(uid(&self.insert(ctx, "LmsLesson", Value::Object(l)).await));
        }
        (ch, ids)
    }
}

/// `n` copies of a request at once; their results in order.
async fn race<F, Fut, R>(n: usize, f: F) -> Vec<Result<R, Error>>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<R, Error>> + Send + 'static,
    R: Send + 'static,
{
    let handles: Vec<_> = (0..n).map(|_| tokio::spawn(f())).collect();
    let mut out = Vec::with_capacity(n);
    for h in handles {
        out.push(h.await.expect("task"));
    }
    out
}

/// True once a statement of this database waits for a lock (asked every 50 ms, up to 5 s). A lock proof holds, in a
/// transaction of its own, THE SAME lock the code takes, starts the operation in a task, waits here until it is blocked,
/// makes the conflicting write in its own transaction and commits: the operation then decides on what is committed.
/// With the code's lock taken out the operation does not wait, and this answers false.
async fn blocked(t: &T) -> bool {
    for _ in 0..100 {
        let mut tx = t.k.db.system_tx().await.unwrap();
        let waiting: i64 = sqlx::query_scalar("select count(*) from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock'")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        drop(tx);
        if waiting >= 1 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

/// Takes the advisory lock `key` in the test's own transaction, as the code takes it.
async fn advisory(held: &mut ferrum_kernel::Tx, key: &str) {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))").bind(key).execute(&mut **held).await.unwrap();
}

/// Both scenarios reset the one test database.
static DB: Mutex<()> = Mutex::new(());

/// An answer as the server sends it: a stored file it names (`SiteResponse::file`) becomes its
/// body, as the server streams it from storage.
async fn served(k: &Kernel, tenant: Uuid, mut r: SiteResponse) -> SiteResponse {
    if let Some(i) = r.headers.iter().position(|(h, _)| h == ferrum_kernel::hooks::STREAM_FILE_HEADER) {
        let id: Uuid = r.headers.remove(i).1.parse().expect("a file id");
        assert!(r.body.is_empty(), "a named file is streamed, never read whole by the app");
        r.body = k.read_file(&Ctx::system(tenant, k.registry.schema(tenant).await.unwrap()), id).await.unwrap().2;
    }
    r
}

#[test]
fn learn_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    // Same runtime shape as the server: unoptimized async hook chains need more than 2 MiB.
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url = std::env::var("FERRUM_LMS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_lms_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 16, ..Default::default() }).await.expect("connect");
    reset(&db).await;
    ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    // Learn without its Commerce connector, which paid_courses_end_to_end tests.
    packages.extend(ferrum_app_lms::packages().expect("app packages").into_iter().filter(|p| !CONNECTORS.contains(&p.name())));
    packages.push(mail_double());
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    let lms_packages: Vec<String> = ferrum_app_lms::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("lms", &lms_packages, ferrum_app_lms::register);
    hooks.own("lms", &lms_packages);
    for source in ferrum_app_lms::reports() {
        ferrum_domain::reports::add_source(source);
    }
    let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
    k.set_file_store(Arc::new(MemFiles(Mutex::new(HashMap::new()))));
    ferrum_domain::maintenance(&k).await.expect("domain maintenance");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "learn".into(),
            name: "Acme Academy".into(),
            admin_email: "admin@learn.test".into(),
            admin_password: PW.into(),
            admin_name: None,
            packages: vec!["lms".into()],
            settings: Some(json!({"fiscal_year_start_month": 4, "timezone": "Europe/Berlin"})),
        })
        .await
        .expect("tenant");
    let session = k.login("learn", "admin@learn.test", PW).await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let site = k.hooks.site("lms").cloned().expect("site registered");
    let t = T { k: k.clone(), tenant, admin: admin.clone(), site: site.clone() };

    let manager = t.user("manager@learn.test", "Mona Manager", "LMS Manager").await;
    let teacher = t.user("teacher@learn.test", "Tara Teacher", "Instructor").await;
    let stranger = t.user("other.teacher@learn.test", "Omar Other", "Instructor").await;
    let asha = t.user("asha@learn.test", "Asha Rao", "Learner").await;
    let ben = t.user("ben@learn.test", "Ben Okafor", "Learner").await;
    let chen = t.user("chen@learn.test", "Chen Wei", "Learner").await;
    let mut racers = vec![];
    for (email, name) in [("dee@learn.test", "Dee Dunn"), ("eli@learn.test", "Eli Ezra"), ("fay@learn.test", "Fay Fox")] {
        racers.push(t.user(email, name, "Learner").await);
    }
    // Someone with no role in this workspace.
    let nobody = {
        let id = t.k.create_user(&t.admin, "nobody@learn.test", "No Body", Some(PW), &[], false).await.expect("user");
        t.k.load_ctx(t.tenant, id, None, "it".into()).await.expect("ctx")
    };
    let today = teacher.today();

    // ───────────── settings and catalog ─────────────
    assert!(field_error(t.try_insert(&manager, "LmsSettings", json!({"video_hosts": "not a host"})).await, "video_hosts").contains("host"));
    t.insert(
        &manager,
        "LmsSettings",
        json!({"public_url": "https://academy.example.com/", "certificate_issuer": "Acme Academy", "certificate_signatory": "Mona Manager",
               "certificate_signatory_title": "Head of Learning", "video_hosts": "videos.acme.test"}),
    )
    .await;
    let eng = uid(&t.insert(&manager, "LmsCategory", json!({"category_name": "Engineering"})).await);
    let general = t.list(&manager, "LmsCategory", json!({"category_name": "General"})).await.unwrap();
    assert_eq!(general.len(), 1, "the General category is seeded");
    let general = uid(&general[0]);

    let basics = t
        .insert(
            &teacher,
            "LmsCourse",
            json!({"title": "Rust Basics", "visibility": "Public", "category": eng, "tags": " Rust, SAFETY ,rust", "estimated_hours": "6.5",
                   "summary": "Ownership, borrowing and your first programs.", "issue_certificate": true,
                   "instructors": [{"instructor": "Teacher@Learn.test"}]}),
        )
        .await;
    let basics_id = uid(&basics);
    assert_eq!(basics["slug"], json!("rust-basics"));
    assert_eq!(basics["tags"], json!("rust, safety"));
    assert_eq!(basics["status"], json!("Draft"));
    assert_eq!(basics["instructors"][0]["instructor_name"], json!("Tara Teacher"));
    let ghost = t.try_insert(&teacher, "LmsCourse", json!({"title": "Ghost", "instructors": [{"instructor": "ghost@learn.test"}]})).await;
    assert!(field_error(ghost, "instructor").contains("no active user"));
    assert_eq!(t.insert(&teacher, "LmsCourse", json!({"title": "Rust Basics"})).await["slug"], json!("rust-basics-2"), "a free slug is chosen");
    assert!(field_error(t.try_insert(&teacher, "LmsCourse", json!({"title": "Other", "slug": "rust-basics"})).await, "slug").contains("already"));
    assert!(field_error(t.try_insert(&teacher, "LmsCourse", json!({"title": "Other", "slug": "Bad Slug"})).await, "slug").contains("lower-case"));
    let empty = t.try_update(&teacher, "LmsCourse", basics_id, json!({"status": "Published"})).await;
    assert!(field_error(empty, "status").contains("at least one lesson"));

    // ───────────── chapters and lessons ─────────────
    let ch1 = t.insert(&teacher, "LmsChapter", json!({"course": basics_id, "title": "Getting Started"})).await;
    let ch2 = t.insert(&teacher, "LmsChapter", json!({"course": basics_id, "title": "Ownership"})).await;
    assert_eq!((ch1["position"].clone(), ch2["position"].clone()), (json!(1), json!(2)));
    let (ch1, ch2) = (uid(&ch1), uid(&ch2));
    assert!(matches!(err(t.try_insert(&stranger, "LmsChapter", json!({"course": basics_id, "title": "Mine"})).await), Error::Forbidden(_)));
    let l1 = t
        .insert(
            &teacher,
            "LmsLesson",
            json!({"chapter": ch1, "title": "Welcome", "content": "# Welcome\nWhat we will build.", "is_preview": true, "duration_minutes": 5}),
        )
        .await;
    assert_eq!(l1["course"], json!(basics_id.to_string()));
    assert_eq!(l1["position"], json!(1));
    let l1 = uid(&l1);
    let bad_video = t
        .try_insert(
            &teacher,
            "LmsLesson",
            json!({"chapter": ch1, "title": "X", "lesson_type": "Video", "video_url": "https://youtube.com.evil.test/watch?v=dQw4w9WgXcQ"}),
        )
        .await;
    assert!(field_error(bad_video, "video_url").contains("allowed video host"));
    let l2 = t
        .insert(
            &teacher,
            "LmsLesson",
            json!({"chapter": ch1, "title": "Installing Rust", "lesson_type": "Video", "video_url": "https://youtu.be/dQw4w9WgXcQ?t=30", "duration_minutes": 10, "content": "Follow along."}),
        )
        .await;
    assert_eq!(l2["video_embed_url"], json!("https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ?start=30"));
    let l2 = uid(&l2);
    let town_hall = t
        .insert(
            &teacher,
            "LmsLesson",
            json!({"chapter": ch1, "title": "Town hall", "lesson_type": "Video", "video_url": "https://videos.acme.test/v/42", "required": false}),
        )
        .await;
    assert_eq!(town_hall["video_embed_url"], json!("https://videos.acme.test/v/42"), "a host allowed in Learn Settings embeds as is");
    k.delete(&teacher, "LmsLesson", uid(&town_hall), None).await.expect("a lesson nobody completed can be deleted");
    let pdf = k.store_file(&teacher, None, "cheatsheet.pdf", "application/pdf", PDF).await.expect("upload");
    let pdf_url = pdf["url"].as_str().unwrap().to_string();
    let missing_file = t
        .try_insert(&teacher, "LmsLesson", json!({"chapter": ch1, "title": "X", "lesson_type": "Document", "attachment": format!("/files/{}", Uuid::now_v7())}))
        .await;
    assert!(field_error(missing_file, "attachment").contains("no uploaded file"));
    let l3 = uid(&t
        .insert(&teacher, "LmsLesson", json!({"chapter": ch1, "title": "Cheat sheet", "lesson_type": "Document", "attachment": pdf_url, "required": false, "is_preview": true, "duration_minutes": 3}))
        .await);

    // ───────────── question bank, quiz, assignment ─────────────
    let q = |v: Value| {
        let mut v = v.as_object().cloned().unwrap();
        v.insert("course".into(), json!(basics_id.to_string()));
        Value::Object(v)
    };
    let qa = uid(&t
        .insert(
            &teacher,
            "LmsQuestion",
            q(json!({"question": "Which keyword declares an immutable binding?", "options": [{"option": "let", "is_correct": true}, {"option": "mut"}, {"option": "var"}, {"option": "const"}],
                     "explanation": "`let` bindings are immutable unless marked `mut`."})),
        )
        .await);
    let qb = uid(&t
        .insert(
            &teacher,
            "LmsQuestion",
            q(json!({"question": "Which of these types are Copy?", "question_type": "Multiple Choice", "points": 2,
                     "options": [{"option": "i32", "is_correct": true}, {"option": "String"}, {"option": "bool", "is_correct": true}, {"option": "Vec<u8>"}]})),
        )
        .await);
    let qc_doc = t
        .insert(&teacher, "LmsQuestion", q(json!({"question": "A value can have two owners at the same time.", "question_type": "True/False", "options": [{"option": "false", "is_correct": true}]})))
        .await;
    let tf: Vec<(String, bool)> =
        qc_doc["options"].as_array().unwrap().iter().map(|o| (o["option"].as_str().unwrap().into(), o["is_correct"].as_bool().unwrap())).collect();
    assert_eq!(tf, vec![("True".into(), false), ("False".into(), true)], "True/False options are made for the author");
    let qc = uid(&qc_doc);
    let qd = uid(&t
        .insert(
            &teacher,
            "LmsQuestion",
            q(json!({"question": "Name the tool that builds and tests Rust projects.", "question_type": "Short Answer", "accepted_answers": [{"answer": "Cargo"}],
                     "explanation": "Cargo is Rust's build tool and package manager."})),
        )
        .await);
    let two_right = t
        .try_insert(&teacher, "LmsQuestion", q(json!({"question": "?", "options": [{"option": "a", "is_correct": true}, {"option": "b", "is_correct": true}]})))
        .await;
    assert!(field_error(two_right, "options").contains("exactly one"));
    let none_right = t
        .try_insert(&teacher, "LmsQuestion", q(json!({"question": "?", "question_type": "Multiple Choice", "options": [{"option": "a"}, {"option": "b"}]})))
        .await;
    assert!(field_error(none_right, "options").contains("at least one"));
    let twins =
        t.try_insert(&teacher, "LmsQuestion", q(json!({"question": "?", "options": [{"option": "Let", "is_correct": true}, {"option": " let "}]}))).await;
    assert!(field_error(twins, "option").contains("read the same"));
    let short_opts = t.try_insert(&teacher, "LmsQuestion", q(json!({"question": "?", "question_type": "Short Answer", "options": [{"option": "a"}]}))).await;
    assert!(field_error(short_opts, "options").contains("accepted answers"));
    let dup_course = t.list(&teacher, "LmsCourse", json!({"slug": "rust-basics-2"})).await.unwrap();
    let foreign = uid(&t
        .insert(&teacher, "LmsQuestion", json!({"course": uid(&dup_course[0]), "question": "Elsewhere?", "question_type": "True/False", "options": [{"option": "True", "is_correct": true}]}))
        .await);
    assert!(matches!(
        err(t
            .try_insert(
                &stranger,
                "LmsQuestion",
                q(json!({"question": "?", "question_type": "True/False", "options": [{"option": "True", "is_correct": true}]}))
            )
            .await),
        Error::Forbidden(_)
    ));

    let quiz_rows = |extra: Value| {
        let mut rows =
            vec![json!({"question": qa}), json!({"question": qb}), json!({"question": qc, "points": "0.5"}), json!({"question": qd, "points": "1.5"})];
        if !extra.is_null() {
            rows.push(extra);
        }
        json!(rows)
    };
    let quiz_body = |questions: Value| {
        json!({"course": basics_id, "title": "Ownership quiz", "passing_percentage": 70, "max_attempts": 3, "time_limit_minutes": 10,
               "shuffle_options": true, "show_answers": "After Last Attempt", "questions": questions})
    };
    assert!(field_error(t.try_insert(&teacher, "LmsQuiz", quiz_body(quiz_rows(json!({"question": foreign})))).await, "question").contains("another course"));
    assert!(field_error(t.try_insert(&teacher, "LmsQuiz", quiz_body(quiz_rows(json!({"question": qa})))).await, "question").contains("twice"));
    let quiz = t.insert(&teacher, "LmsQuiz", quiz_body(quiz_rows(Value::Null))).await;
    assert_eq!(quiz["question_count"], json!(4));
    assert_eq!(dec(&quiz["total_points"]), n("5"));
    let points: Vec<Decimal> = quiz["questions"].as_array().unwrap().iter().map(|r| dec(&r["points"])).collect();
    assert_eq!(points, vec![n("1"), n("2"), n("0.5"), n("1.5")], "a row without points takes the question's");
    let quiz_id = uid(&quiz);
    let too_many = t.try_update(&teacher, "LmsQuiz", quiz_id, json!({"questions_per_attempt": 9})).await;
    assert!(field_error(too_many, "questions_per_attempt").contains("only 4"));

    let essay = t
        .insert(
            &teacher,
            "LmsAssignment",
            json!({"course": basics_id, "title": "Borrow checker essay", "instructions": "Explain borrowing in 300 words.", "max_score": 100, "passing_score": 60,
                   "due_days": 7, "max_submissions": 3}),
        )
        .await;
    let essay_id = uid(&essay);
    let both = t.try_insert(&teacher, "LmsAssignment", json!({"course": basics_id, "title": "X", "due_date": today.to_string(), "due_days": 3})).await;
    assert!(field_error(both, "one_deadline").contains("not both"));
    let no_quiz = t.try_insert(&teacher, "LmsLesson", json!({"chapter": ch2, "title": "Quiz without quiz", "lesson_type": "Quiz"})).await;
    assert!(field_error(no_quiz, "quiz").contains("required"));
    let l4 = uid(&t
        .insert(&teacher, "LmsLesson", json!({"chapter": ch2, "title": "Ownership quiz", "lesson_type": "Quiz", "quiz": quiz_id, "duration_minutes": 15}))
        .await);
    assert!(matches!(
        err(t.try_insert(&teacher, "LmsLesson", json!({"chapter": ch2, "title": "Same quiz", "lesson_type": "Quiz", "quiz": quiz_id})).await),
        Error::Conflict(_)
    ));
    let l5 = uid(&t
        .insert(
            &teacher,
            "LmsLesson",
            json!({"chapter": ch2, "title": "Borrow checker essay", "lesson_type": "Assignment", "assignment": essay_id, "duration_minutes": 30}),
        )
        .await);

    let basics = t.update(&teacher, "LmsCourse", basics_id, json!({"status": "Published"})).await;
    assert!(basics["published_at"].is_string());
    assert_eq!((basics["lesson_count"].clone(), basics["total_minutes"].clone()), (json!(5), json!(63)));
    assert!(t.try_update(&stranger, "LmsCourse", basics_id, json!({"summary": "Hijacked"})).await.is_err(), "only the course's instructors edit it");

    // Learners never read course content, the question bank or quizzes through the generic API.
    for entity in ["LmsLesson", "LmsChapter", "LmsQuiz", "LmsQuestion", "LmsAssignment", "LmsCohort"] {
        assert!(matches!(t.list(&asha, entity, json!([])).await, Err(Error::Forbidden(_))), "{entity}");
    }
    assert!(matches!(k.get(&asha, "LmsQuestion", qd, false).await, Err(Error::Forbidden(_))));

    // Other courses: one requiring Rust Basics, an invitation-only workshop, a public draft.
    let course = |title: &str, extra: Value| {
        let mut v = extra.as_object().cloned().unwrap_or_default();
        v.insert("title".into(), json!(title));
        v.insert("instructors".into(), json!([{"instructor": "teacher@learn.test"}]));
        Value::Object(v)
    };
    let advanced = uid(&t.insert(&teacher, "LmsCourse", course("Rust Advanced", json!({"prerequisites": [{"course": basics_id}]}))).await);
    let (_, adv_lessons) = t.chapter(&teacher, advanced, "Traits", &[json!({"title": "Traits in depth"})]).await;
    t.update(&teacher, "LmsCourse", advanced, json!({"status": "Published"})).await;
    let invite = uid(&t
        .insert(&teacher, "LmsCourse", course("Invite Only Workshop", json!({"visibility": "Public", "self_enrollment": false, "category": general})))
        .await);
    let (_, inv_lessons) = t.chapter(&teacher, invite, "Day one", &[json!({"title": "Morning"}), json!({"title": "Afternoon"})]).await;
    t.update(&teacher, "LmsCourse", invite, json!({"status": "Published"})).await;
    let draft = uid(&t.insert(&teacher, "LmsCourse", course("Public Draft", json!({"visibility": "Public"}))).await);
    t.chapter(&teacher, draft, "Soon", &[json!({"title": "Coming soon"})]).await;
    let cycle = t.try_update(&teacher, "LmsCourse", basics_id, json!({"prerequisites": [{"course": advanced}]})).await;
    assert!(field_error(cycle, "prerequisites").contains("cycle"));

    // ───────────── a cohort and its sessions across a daylight-saving change ─────────────
    let bad_zone = t
        .try_insert(
            &teacher,
            "LmsCohort",
            json!({"course": basics_id, "title": "X", "start_date": today.to_string(), "end_date": today.to_string(), "time_zone": "Mars/Olympus"}),
        )
        .await;
    assert!(field_error(bad_zone, "time_zone").contains("IANA"));
    let cohort = uid(&t
        .insert(
            &teacher,
            "LmsCohort",
            json!({"course": basics_id, "title": "Autumn cohort", "start_date": (today - chrono::Duration::days(7)).to_string(),
                   "end_date": (today + chrono::Duration::days(90)).to_string(), "time_zone": "Europe/Berlin", "capacity": 2,
                   "instructors": [{"instructor": "teacher@learn.test"}]}),
        )
        .await);
    let plan = t
        .act(
            &teacher,
            "LmsCohort",
            cohort,
            "schedule_sessions",
            json!({"first_date": "2027-03-23", "time": "18:00", "count": 2, "title": "Live Q&A", "join_url": "https://meet.acme.test/rust"}),
        )
        .await;
    assert_eq!(plan["time_zone"], json!("Europe/Berlin"));
    let starts: Vec<&str> = plan["scheduled"].as_array().unwrap().iter().map(|x| x["starts_at"].as_str().unwrap()).collect();
    assert_eq!(starts, vec!["2027-03-23T17:00:00.000Z", "2027-03-30T16:00:00.000Z"], "18:00 in Berlin on both sides of the clock change");
    assert_eq!(plan["scheduled"][1]["local_start"], json!("2027-03-30T18:00:00+02:00"));
    let stored = t.get("LmsCohort", cohort).await;
    let titles: Vec<&str> = stored["sessions"].as_array().unwrap().iter().map(|x| x["title"].as_str().unwrap()).collect();
    assert_eq!(titles, vec!["Live Q&A 1", "Live Q&A 2"]);
    let insecure = t
        .try_act(
            &teacher,
            "LmsCohort",
            cohort,
            "schedule_sessions",
            json!({"first_date": "2027-04-06", "time": "18:00", "join_url": "http://meet.acme.test/x"}),
        )
        .await;
    assert!(field_error(insecure, "join_url").contains("https"));
    assert!(matches!(
        err(t.try_act(&stranger, "LmsCohort", cohort, "schedule_sessions", json!({"first_date": "2027-04-06", "time": "18:00"})).await),
        Error::Forbidden(_)
    ));

    // ───────────── enrolling ─────────────
    let refused = err(t.try_insert(&asha, "LmsEnrollment", json!({"course": draft})).await);
    assert!(refused.to_string().contains("not open for enrolment"), "{refused}");
    let refused = err(t.try_insert(&ben, "LmsEnrollment", json!({"course": invite})).await);
    assert!(refused.to_string().contains("by invitation"), "{refused}");
    assert!(field_error(t.try_insert(&asha, "LmsEnrollment", json!({"course": advanced})).await, "course").contains("Rust Basics"));
    let ea = t.insert(&asha, "LmsEnrollment", json!({"course": basics_id})).await;
    assert_eq!(ea["learner"], json!("asha@learn.test"));
    assert_eq!(ea["learner_name"], json!("Asha Rao"));
    assert_eq!(ea["status"], json!("Active"));
    assert_eq!(ea["total_lessons"], json!(4), "the four required lessons");
    assert!(ea["number"].as_str().unwrap().starts_with("ENR-"));
    let ea = uid(&ea);
    assert_eq!(t.notes(&asha, "Enrolled: Rust Basics").await, 1);
    assert!(matches!(err(t.try_insert(&asha, "LmsEnrollment", json!({"course": basics_id})).await), Error::Conflict(_)), "one enrolment per course");
    assert!(matches!(err(t.try_insert(&ben, "LmsEnrollment", json!({"course": basics_id, "learner": "chen@learn.test"})).await), Error::Forbidden(_)));
    let eb = uid(&t.insert(&ben, "LmsEnrollment", json!({"course": basics_id, "cohort": cohort})).await);

    // Three learners race for the cohort's last place: exactly one gets it.
    let mut handles = vec![];
    for r in &racers {
        let (k, r) = (k.clone(), r.clone());
        let body = obj(json!({"course": basics_id, "cohort": cohort}));
        handles.push(tokio::spawn(async move { k.insert(&r, "LmsEnrollment", body).await }));
    }
    let mut outcomes = vec![];
    for h in handles {
        outcomes.push(h.await.unwrap());
    }
    assert_eq!(outcomes.iter().filter(|o| o.is_ok()).count(), 1, "{outcomes:?}");
    for o in outcomes.iter().filter_map(|o| o.as_ref().err()) {
        assert!(matches!(o, Error::Conflict(m) if m.contains("is full")), "{o:?}");
    }
    let winner_at = outcomes.iter().position(|o| o.is_ok()).unwrap();
    let winner = racers[winner_at].clone();
    let losers: Vec<Ctx> = racers.iter().enumerate().filter(|(i, _)| *i != winner_at).map(|(_, c)| c.clone()).collect();
    assert_eq!(t.count("select count(*) from e_lms_enrollment where tenant_id = $1 and cohort = $2 and $3 = $3", cohort, "").await, 2);

    let bulk =
        t.act(&teacher, "LmsCourse", basics_id, "enroll_learners", json!({"learners": ["chen@learn.test", "ASHA@learn.test", "ghost@learn.test"]})).await;
    assert_eq!(bulk["enrolled"].as_array().unwrap().len(), 1);
    assert_eq!(bulk["enrolled"][0]["learner"], json!("chen@learn.test"));
    assert_eq!(bulk["already_enrolled"][0]["learner"], json!("asha@learn.test"));
    assert!(bulk["skipped"][0]["reason"].as_str().unwrap().contains("no active user"), "{bulk}");
    let echen = vid(&bulk["enrolled"][0]["enrollment"]);
    assert_eq!(
        t.count("select count(*) from notification where tenant_id = $1 and user_id = $2 and body like $3", chen.user, "Tara Teacher enrolled you%").await,
        1
    );
    let full = t.act(&teacher, "LmsCourse", basics_id, "enroll_learners", json!({"learners": [losers[0].email.clone()], "cohort": cohort})).await;
    assert!(full["skipped"][0]["reason"].as_str().unwrap().contains("full"), "{full}");
    assert!(t.try_act(&stranger, "LmsCourse", basics_id, "enroll_learners", json!({"learners": ["dee@learn.test"]})).await.is_err());
    let invited = t.act(&teacher, "LmsCourse", invite, "enroll_learners", json!({"learners": ["ben@learn.test"]})).await;
    let einv = vid(&invited["enrolled"][0]["enrollment"]);

    // Learners see their own records only.
    let mine = t.list(&ben, "LmsEnrollment", json!([])).await.unwrap();
    assert_eq!(mine.len(), 2);
    assert!(mine.iter().all(|e| e["learner"] == json!("ben@learn.test")));
    assert!(matches!(k.get(&ben, "LmsEnrollment", ea, false).await, Err(Error::NotFound(_))));
    assert!(matches!(err(t.try_act(&ben, "LmsEnrollment", ea, "complete_lesson", json!({"lesson": l1})).await), Error::NotFound(_)));

    // ───────────── progress ─────────────
    let p = t.act(&asha, "LmsEnrollment", ea, "complete_lesson", json!({"lesson": l1})).await;
    assert_eq!((dec(&p["progress_percent"]), p["completed_lessons"].clone(), p["total_lessons"].clone()), (n("25"), json!(1), json!(4)));
    assert_eq!(p["newly_completed"], json!(true));
    let again = t.act(&asha, "LmsEnrollment", ea, "complete_lesson", json!({"lesson": l1})).await;
    assert_eq!((dec(&again["progress_percent"]), again["newly_completed"].clone()), (n("25"), json!(false)), "completing twice changes nothing");
    let optional = t.act(&asha, "LmsEnrollment", ea, "complete_lesson", json!({"lesson": l3})).await;
    assert_eq!(dec(&optional["progress_percent"]), n("25"), "optional lessons do not count");
    let by_hand = err(t.try_act(&asha, "LmsEnrollment", ea, "complete_lesson", json!({"lesson": l4})).await);
    assert!(by_hand.to_string().contains("passing the quiz"), "{by_hand}");
    assert!(
        field_error(t.try_act(&asha, "LmsEnrollment", ea, "complete_lesson", json!({"lesson": adv_lessons[0]})).await, "lesson")
            .contains("not a lesson of this course")
    );
    let outline = t.act(&asha, "LmsEnrollment", ea, "outline", json!({})).await;
    assert_eq!(outline["next_lesson"]["id"], json!(l2.to_string()));
    assert_eq!(outline["chapters"][0]["lessons"][0]["completed"], json!(true));
    assert_eq!(outline["chapters"][1]["lessons"][0]["lesson_type"], json!("Quiz"));
    let opened = t.act(&asha, "LmsEnrollment", ea, "open_lesson", json!({"lesson": l3})).await;
    assert_eq!(opened["lesson"]["file_url"], json!(format!("/api/app/lms/lessons/{l3}/file")));
    assert_eq!(opened["completed"], json!(true));
    assert_eq!(t.get("LmsEnrollment", ea).await["last_lesson"], json!(l3.to_string()), "opening a lesson makes it the resume point");

    // ───────────── quiz attempts ─────────────
    let started = t.act(&asha, "LmsEnrollment", ea, "start_quiz", json!({"quiz": quiz_id})).await;
    assert_eq!(started["resumed"], json!(false));
    let a1 = started["attempt"].clone();
    let a1_id = vid(&a1["id"]);
    assert_eq!((a1["attempt_no"].clone(), a1["status"].clone()), (json!(1), json!("In Progress")));
    assert_eq!(a1["answers"].as_array().unwrap().len(), 4);
    assert_eq!(dec(&a1["max_score"]), n("5"));
    let left = a1["seconds_left"].as_i64().unwrap();
    assert!((590..=600).contains(&left), "{left}");
    let resumed = t.act(&asha, "LmsEnrollment", ea, "start_quiz", json!({"quiz": quiz_id})).await;
    assert_eq!((resumed["resumed"].clone(), resumed["attempt"]["id"].clone()), (json!(true), a1["id"].clone()), "starting again resumes");

    // Answer leak: nothing a learner can reach tells the right answers before submitting.
    let mut option_ids = vec![];
    for question in [qa, qb, qc] {
        for o in k.get(&teacher, "LmsQuestion", question, false).await.unwrap()["options"].as_array().unwrap() {
            option_ids.push(o["id"].as_str().unwrap().to_string());
        }
    }
    let leaks = |what: &str, v: &Value| {
        let text = v.to_string();
        assert!(!text.contains("Cargo"), "{what} reveals the accepted answer: {text}");
        assert!(!text.contains("immutable unless"), "{what} reveals an explanation");
        assert!(!text.contains("\"is_correct\":true"), "{what} marks a correct option");
        for id in &option_ids {
            assert!(!text.contains(id.as_str()), "{what} exposes answer-key option ids");
        }
    };
    leaks("start_quiz", &started);
    leaks("get", &Value::Object(k.get(&asha, "LmsQuizAttempt", a1_id, true).await.unwrap()));
    leaks("list", &json!(t.list(&asha, "LmsQuizAttempt", json!([])).await.unwrap()));
    leaks("audit trail", &k.audit_trail(&asha, "LmsQuizAttempt", a1_id).await.unwrap());
    leaks("print", &json!(k.render_print(&asha, "LmsQuizAttempt", a1_id).await.unwrap()));
    leaks("preview", &Value::Object(k.preview(&asha, "LmsQuizAttempt", obj(json!({"quiz": quiz_id}))).await.unwrap()));
    leaks("lesson page", &t.page(Some(&asha), &format!("/lessons/{l4}")).await);
    assert!(t.list(&asha, "LmsQuizAttempt", json!([["answers.is_correct", "=", true]])).await.unwrap().is_empty(), "filters cannot probe the key either");
    assert!(matches!(k.audit_trail(&asha, "LmsQuestion", qd).await, Err(Error::Forbidden(_))), "nor the question bank's history");

    let saved = t
        .act(&asha, "LmsQuizAttempt", a1_id, "save_answers", json!({"answers": {qa.to_string(): key(&a1, qa, "mut"), qc.to_string(): key(&a1, qc, "False")}}))
        .await;
    assert_eq!(row(&saved["attempt"], qa)["response"], json!([key(&a1, qa, "mut")]));
    assert!(
        field_error(t.try_act(&asha, "LmsQuizAttempt", a1_id, "save_answers", json!({"answers": {qa.to_string(): "not-a-key"}})).await, "answers")
            .contains("not one of")
    );
    assert!(
        matches!(err(t.try_act(&ben, "LmsQuizAttempt", a1_id, "submit_answers", json!({})).await), Error::NotFound(_)),
        "other learners cannot even see it"
    );
    let r1 =
        t.act(&asha, "LmsQuizAttempt", a1_id, "submit_answers", json!({"answers": {qb.to_string(): [key(&a1, qb, "i32")], qd.to_string(): "Cargo"}})).await;
    assert_eq!((r1["status"].clone(), dec(&r1["score"]), dec(&r1["percentage"]), r1["passed"].clone()), (json!("Submitted"), n("2"), n("40"), json!(false)));
    let done = &r1["attempt"];
    let graded: Vec<(bool, Decimal)> =
        [qa, qb, qc, qd].iter().map(|q| (row(done, *q)["is_correct"].as_bool().unwrap(), dec(&row(done, *q)["points_awarded"]))).collect();
    assert_eq!(graded, vec![(false, n("0")), (false, n("0")), (true, n("0.5")), (true, n("1.5"))], "no partial credit for half the right options");
    for q in [qa, qb, qc, qd] {
        assert!(row(done, q)["correct_answer"].is_null(), "answers stay hidden until the last attempt or a pass");
    }
    assert!(t.try_act(&asha, "LmsQuizAttempt", a1_id, "save_answers", json!({})).await.is_err(), "a submitted attempt takes no answers");
    let review = t.act(&teacher, "LmsQuizAttempt", a1_id, "review", json!({})).await;
    let qd_review = review["answers"].as_array().unwrap().iter().find(|r| r["question"] == json!(qd.to_string())).unwrap();
    assert_eq!(qd_review["correct_answer"], json!(["Cargo"]));
    assert!(matches!(err(t.try_act(&asha, "LmsQuizAttempt", a1_id, "review", json!({})).await), Error::Forbidden(_)));
    assert!(matches!(err(t.try_update(&asha, "LmsQuizAttempt", a1_id, json!({"score": "5"})).await), Error::Forbidden(_)));
    assert!(t.try_update(&teacher, "LmsQuizAttempt", a1_id, json!({})).await.unwrap_err().to_string().contains("start_quiz"));

    // Attempt 2 runs out of time: what was saved in time counts, the late answers do not.
    let a2 = t.act(&asha, "LmsEnrollment", ea, "start_quiz", json!({"quiz": quiz_id})).await["attempt"].clone();
    let a2_id = vid(&a2["id"]);
    assert_eq!(a2["attempt_no"], json!(2));
    t.act(&asha, "LmsQuizAttempt", a2_id, "save_answers", json!({"answers": {qa.to_string(): key(&a2, qa, "let")}})).await;
    t.sql(
        "update e_lms_quiz_attempt set started_at = now() - interval '12 minutes', deadline = now() - interval '2 minutes' where tenant_id = $1 and id = $2",
        a2_id,
    )
    .await;
    let all_right = json!({"answers": {qa.to_string(): key(&a2, qa, "let"), qb.to_string(): [key(&a2, qb, "i32"), key(&a2, qb, "bool")],
                                       qc.to_string(): key(&a2, qc, "False"), qd.to_string(): "cargo"}});
    let r2 = t.act(&asha, "LmsQuizAttempt", a2_id, "submit_answers", all_right).await;
    assert_eq!(
        (r2["status"].clone(), r2["late_answers_ignored"].clone(), dec(&r2["score"]), dec(&r2["percentage"])),
        (json!("Timed Out"), json!(true), n("1"), n("20"))
    );

    // Attempt 3 passes exactly on the mark (3.5 of 5 = 70%) and, being a pass, reveals the answers.
    let a3 = t.act(&asha, "LmsEnrollment", ea, "start_quiz", json!({"quiz": quiz_id})).await["attempt"].clone();
    let a3_id = vid(&a3["id"]);
    let r3 = t
        .act(
            &asha,
            "LmsQuizAttempt",
            a3_id,
            "submit_answers",
            json!({"answers": {qa.to_string(): key(&a3, qa, "mut"), qb.to_string(): [key(&a3, qb, "bool"), key(&a3, qb, "i32")], qc.to_string(): key(&a3, qc, "True"), qd.to_string(): "  CARGO  "}}),
        )
        .await;
    assert_eq!((dec(&r3["score"]), dec(&r3["percentage"]), r3["passed"].clone()), (n("3.5"), n("70"), json!(true)));
    let done = &r3["attempt"];
    assert_eq!(texts(&row(done, qa)["correct_answer"]), BTreeSet::from(["let".to_string()]));
    assert_eq!(texts(&row(done, qb)["correct_answer"]), BTreeSet::from(["i32".to_string(), "bool".to_string()]));
    assert_eq!(texts(&row(done, qc)["correct_answer"]), BTreeSet::from(["False".to_string()]));
    assert_eq!(texts(&row(done, qd)["correct_answer"]), BTreeSet::from(["Cargo".to_string()]));
    assert!(row(done, qa)["explanation"].as_str().unwrap().contains("immutable"));
    let used_up = err(t.try_act(&asha, "LmsEnrollment", ea, "start_quiz", json!({"quiz": quiz_id})).await);
    assert!(used_up.to_string().contains("all 3 attempts"), "{used_up}");
    assert_eq!(dec(&t.get("LmsEnrollment", ea).await["progress_percent"]), n("50"), "passing the quiz completed its lesson");

    // Ben's attempt times out with nobody there: maintenance closes it with his saved answers.
    let b1 = t.act(&ben, "LmsEnrollment", eb, "start_quiz", json!({"quiz": quiz_id})).await["attempt"].clone();
    let b1_id = vid(&b1["id"]);
    t.act(
        &ben,
        "LmsQuizAttempt",
        b1_id,
        "save_answers",
        json!({"answers": {qa.to_string(): key(&b1, qa, "let"), qb.to_string(): [key(&b1, qb, "i32"), key(&b1, qb, "bool")]}}),
    )
    .await;
    t.sql("update e_lms_quiz_attempt set deadline = now() - interval '1 minute' where tenant_id = $1 and id = $2", b1_id).await;
    ferrum_app_lms::maintenance(&k, t.tenant).await.expect("maintenance");
    let b1 = t.get("LmsQuizAttempt", b1_id).await;
    assert_eq!((b1["status"].clone(), dec(&b1["score"]), dec(&b1["percentage"]), b1["passed"].clone()), (json!("Timed Out"), n("3"), n("60"), json!(false)));

    // Chen hammers the quiz: concurrent starts share one attempt, and the limit of 3 holds.
    let start_chen = || {
        let (k, ctx) = (k.clone(), chen.clone());
        async move { k.run_action(&ctx, "LmsEnrollment", echen, "start_quiz", json!({"quiz": quiz_id})).await }
    };
    let submit_chen = |attempt: Uuid| {
        let (k, ctx) = (k.clone(), chen.clone());
        async move { k.run_action(&ctx, "LmsQuizAttempt", attempt, "submit_answers", json!({})).await.expect("submit") }
    };
    let round = race(6, start_chen).await;
    let ids: BTreeSet<String> = round.iter().map(|r| r.as_ref().expect("start")["attempt"]["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(ids.len(), 1, "six concurrent starts, one attempt");
    assert_eq!(round.iter().filter(|r| r.as_ref().unwrap()["resumed"] == json!(false)).count(), 1);
    submit_chen(ids.iter().next().unwrap().parse().unwrap()).await;
    let second = start_chen().await.expect("second attempt");
    submit_chen(vid(&second["attempt"]["id"])).await;
    let round = race(6, start_chen).await;
    let ids: BTreeSet<String> = round.iter().map(|r| r.as_ref().expect("start")["attempt"]["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(ids.len(), 1);
    submit_chen(ids.iter().next().unwrap().parse().unwrap()).await;
    let round = race(6, start_chen).await;
    assert!(round.iter().all(|r| r.as_ref().is_err_and(|e| e.to_string().contains("all 3 attempts"))), "{round:?}");
    assert_eq!(t.count("select count(*) from e_lms_quiz_attempt where tenant_id = $1 and enrollment = $2 and $3 = $3", echen, "").await, 3);

    // ───────────── the assignment ─────────────
    let sub1 = t.insert(&asha, "LmsAssignmentSubmission", json!({"assignment": essay_id, "answer": "Ownership moves values; borrowing lends them."})).await;
    assert_eq!((sub1["status"].clone(), sub1["submission_no"].clone(), sub1["late"].clone()), (json!("Submitted"), json!(1), json!(false)));
    assert_eq!(sub1["due_date"], json!((today + chrono::Duration::days(7)).to_string()));
    let sub1 = uid(&sub1);
    assert_eq!(t.notes(&teacher, "New submission: Borrow checker essay").await, 1);
    let pending = err(t.try_insert(&asha, "LmsAssignmentSubmission", json!({"assignment": essay_id, "answer": "Again"})).await);
    assert!(pending.to_string().contains("waiting to be graded"), "{pending}");
    t.update(&asha, "LmsAssignmentSubmission", sub1, json!({"answer": "Ownership moves values; borrowing lends them temporarily."})).await;
    assert!(
        field_error(t.try_update(&asha, "LmsAssignmentSubmission", sub1, json!({"attachment": pdf_url})).await, "attachment").contains("you uploaded yourself")
    );
    let mine_file = k.store_file(&asha, None, "essay.pdf", "application/pdf", b"%PDF-1.4 essay").await.unwrap();
    let with_file = t.update(&asha, "LmsAssignmentSubmission", sub1, json!({"attachment": mine_file["url"]})).await;
    assert_eq!(with_file["attachment"], mine_file["url"]);
    assert!(k.read_file(&teacher, vid(&mine_file["id"])).await.is_ok(), "the file follows the submission: its instructors can read it");
    assert!(matches!(err(t.try_act(&stranger, "LmsAssignmentSubmission", sub1, "grade", json!({"score": 90})).await), Error::Forbidden(_)));
    assert!(matches!(err(t.try_act(&asha, "LmsAssignmentSubmission", sub1, "grade", json!({"score": 100})).await), Error::Forbidden(_)));
    assert!(field_error(t.try_act(&teacher, "LmsAssignmentSubmission", sub1, "grade", json!({"score": 101})).await, "score").contains("between 0 and 100"));
    // What the record pages can give, these actions ask for (a page's dialog sends the score as text).
    let asks = |entity: &str, name: &str| -> Vec<String> {
        let actions = &teacher.schema.entity(entity).unwrap().def.actions;
        actions.iter().find(|a| a.name == name).unwrap().params.iter().map(|p| p.name.clone()).collect()
    };
    assert_eq!(asks("LmsAssignmentSubmission", "grade"), ["outcome", "score", "feedback", "rubric"]);
    assert_eq!(asks("LmsCertificate", "revoke"), ["reason"]);
    assert_eq!(asks("LmsCourse", "enroll_learners"), ["learners", "cohort"]);
    assert_eq!(asks("LmsCohort", "schedule_sessions"), ["first_date", "time", "count", "every_days", "duration_minutes", "title", "join_url"]);
    let g1 = t.act(&teacher, "LmsAssignmentSubmission", sub1, "grade", json!({"score": "40", "feedback": "Explain lifetimes too."})).await;
    assert_eq!(
        (g1["submission"]["status"].clone(), g1["submission"]["passed"].clone(), dec(&g1["submission"]["score"])),
        (json!("Graded"), json!(false), n("40"))
    );
    assert_eq!(g1["submission"]["graded_by"], json!("teacher@learn.test"));
    assert_eq!(t.notes(&asha, "Assignment graded: Borrow checker essay").await, 1);
    assert!(t.try_update(&asha, "LmsAssignmentSubmission", sub1, json!({"answer": "sneaky"})).await.unwrap_err().to_string().contains("graded"));
    let sub2 = t.insert(&asha, "LmsAssignmentSubmission", json!({"assignment": essay_id, "answer": "Now with lifetimes."})).await;
    assert_eq!(sub2["submission_no"], json!(2));
    let g2 = t.act(&teacher, "LmsAssignmentSubmission", uid(&sub2), "grade", json!({"outcome": "Needs Revision", "feedback": "Add an example."})).await;
    assert_eq!((g2["submission"]["status"].clone(), g2["submission"]["score"].clone()), (json!("Needs Revision"), Value::Null));
    let sub3 = uid(&t.insert(&asha, "LmsAssignmentSubmission", json!({"assignment": essay_id, "answer": "Lifetimes, with an example."})).await);
    let g3 = t.act(&teacher, "LmsAssignmentSubmission", sub3, "grade", json!({"score": "85.5", "feedback": "Great work."})).await;
    assert_eq!((g3["submission"]["passed"].clone(), dec(&g3["submission"]["score"])), (json!(true), n("85.5")));
    assert_eq!(t.notes(&asha, "Assignment graded").await, 3);
    let after = err(t.try_insert(&asha, "LmsAssignmentSubmission", json!({"assignment": essay_id, "answer": "More"})).await);
    assert!(after.to_string().contains("already passed"), "{after}");
    assert_eq!(dec(&t.get("LmsEnrollment", ea).await["progress_percent"]), n("75"), "the passing submission completed its lesson");

    // ───────────── completion and one certificate, whatever races ─────────────
    let finish = || {
        let (k, ctx) = (k.clone(), asha.clone());
        async move { k.run_action(&ctx, "LmsEnrollment", ea, "complete_lesson", json!({"lesson": l2})).await }
    };
    assert!(race(5, finish).await.iter().all(|r| r.is_ok()));
    let done = t.get("LmsEnrollment", ea).await;
    assert_eq!((done["status"].clone(), dec(&done["progress_percent"])), (json!("Completed"), n("100")));
    assert!(done["completed_at"].is_string());
    assert_eq!(
        t.count("select count(*) from e_lms_certificate where tenant_id = $1 and enrollment = $2 and $3 = $3", ea, "").await,
        1,
        "exactly one certificate"
    );
    let cert_id = vid(&done["certificate"]);
    let cert = t.get("LmsCertificate", cert_id).await;
    let number = cert["number"].as_str().unwrap().to_string();
    assert_eq!(number, format!("CERT-{}-000001", chrono::Datelike::year(&today)));
    let code = cert["verification_code"].as_str().unwrap().to_string();
    assert_eq!(code.len(), 39);
    assert_eq!((cert["learner_name"].clone(), cert["course_title"].clone(), cert["status"].clone()), (json!("Asha Rao"), json!("Rust Basics"), json!("Valid")));
    assert_eq!((cert["issuer"].clone(), cert["signatory"].clone()), (json!("Acme Academy"), json!("Mona Manager")));
    assert_eq!(cert["verification_url"], json!(format!("https://academy.example.com/api/site/learn/lms/certificates/{code}")));
    assert_eq!(t.notes(&asha, "Certificate issued: Rust Basics").await, 1);
    assert!(
        t.try_insert(&manager, "LmsCertificate", json!({"enrollment": ea, "course": basics_id, "learner": "asha@learn.test"})).await.is_err(),
        "certificates are never typed in"
    );
    let printed = k.render_print(&asha, "LmsCertificate", cert_id).await.expect("learner prints her certificate");
    assert!(printed.contains("Certificate of Completion") && printed.contains("Asha Rao") && printed.contains(&code));
    assert!(matches!(k.get(&ben, "LmsCertificate", cert_id, false).await, Err(Error::NotFound(_))));

    // The prerequisite is met now; Chen's is not.
    t.insert(&asha, "LmsEnrollment", json!({"course": advanced})).await;
    assert!(field_error(t.try_insert(&chen, "LmsEnrollment", json!({"course": advanced})).await, "course").contains("Rust Basics"));
    let path = uid(&t
        .insert(&teacher, "LmsLearningPath", json!({"title": "Rustacean", "status": "Published", "courses": [{"course": basics_id}, {"course": advanced}]}))
        .await);
    assert!(
        field_error(
            t.try_insert(&teacher, "LmsLearningPath", json!({"title": "Twice", "courses": [{"course": basics_id}, {"course": basics_id}]})).await,
            "course"
        )
        .contains("twice")
    );
    let joined = t.act(&chen, "LmsLearningPath", path, "join", json!({})).await;
    assert_eq!(joined["already_enrolled"].as_array().unwrap().len(), 1);
    assert!(joined["skipped"][0]["reason"].as_str().unwrap().contains("Rust Basics"), "{joined}");

    // Course changes move progress: a new required lesson, then gone again.
    let l6 = t.chapter(&teacher, basics_id, "Wrap-up", &[json!({"title": "Next steps"})]).await;
    let moved = t.get("LmsEnrollment", ea).await;
    assert_eq!((dec(&moved["progress_percent"]), moved["total_lessons"].clone(), moved["status"].clone()), (n("80"), json!(5), json!("Completed")));
    assert!(k.delete(&teacher, "LmsLesson", l3, None).await.unwrap_err().to_string().contains("make it optional"));
    k.delete(&teacher, "LmsLesson", l6.1[0], None).await.expect("delete the new lesson");
    k.delete(&teacher, "LmsChapter", l6.0, None).await.expect("and its chapter");
    assert_eq!(dec(&t.get("LmsEnrollment", ea).await["progress_percent"]), n("100"));

    // A change that completes someone: maintenance finishes the enrolment.
    t.act(&ben, "LmsEnrollment", einv, "complete_lesson", json!({"lesson": inv_lessons[0]})).await;
    t.update(&teacher, "LmsLesson", inv_lessons[1], json!({"required": false})).await;
    let ready = t.get("LmsEnrollment", einv).await;
    assert_eq!((dec(&ready["progress_percent"]), ready["status"].clone()), (n("100"), json!("Active")));
    ferrum_app_lms::maintenance(&k, t.tenant).await.expect("maintenance");
    let finished = t.get("LmsEnrollment", einv).await;
    assert_eq!((finished["status"].clone(), finished["certificate"].clone()), (json!("Completed"), Value::Null), "this course gives no certificate");
    assert_eq!(t.notes(&ben, "Course completed: Invite Only Workshop").await, 1);

    // Withdrawing frees the cohort place, which someone else takes.
    t.act(&ben, "LmsEnrollment", eb, "withdraw", json!({})).await;
    assert!(t.try_act(&ben, "LmsEnrollment", eb, "complete_lesson", json!({"lesson": l1})).await.is_err(), "withdrawn: no progress");
    let late_comer = losers[0].clone();
    t.insert(&late_comer, "LmsEnrollment", json!({"course": basics_id, "cohort": cohort})).await;
    let back = err(t.try_act(&ben, "LmsEnrollment", eb, "reactivate", json!({})).await);
    assert!(matches!(&back, Error::Conflict(m) if m.contains("full")), "{back:?}");

    // ───────────── reminders: once per session, to the cohort and its instructors ─────────────
    let mut sessions = t.get("LmsCohort", cohort).await["sessions"].as_array().unwrap().clone();
    let soon = chrono::Utc::now() + chrono::Duration::minutes(30);
    let later = chrono::Utc::now() + chrono::Duration::hours(3);
    sessions.push(json!({"title": "Kick-off", "starts_at": soon.to_rfc3339(), "duration_minutes": 45, "join_url": "https://meet.acme.test/kickoff"}));
    sessions.push(json!({"title": "Later", "starts_at": later.to_rfc3339()}));
    t.update(&teacher, "LmsCohort", cohort, json!({"sessions": sessions})).await;
    let (x, y) = tokio::join!(ferrum_app_lms::maintenance(&k, t.tenant), ferrum_app_lms::maintenance(&k, t.tenant));
    x.expect("maintenance");
    y.expect("maintenance");
    ferrum_app_lms::maintenance(&k, t.tenant).await.expect("maintenance");
    for (who, expected) in [(&winner, 1), (&late_comer, 1), (&teacher, 1), (&ben, 0), (&asha, 0)] {
        assert_eq!(t.notes(who, "Live session soon: Kick-off").await, expected, "{}", who.email);
    }
    assert_eq!(t.notes(&winner, "Live session soon: Later").await, 0, "outside the reminder window");
    let body = t
        .count(
            "select count(*) from notification where tenant_id = $1 and user_id = $2 and body like $3",
            winner.user,
            "%Join: https://meet.acme.test/kickoff%",
        )
        .await;
    assert_eq!(body, 1);

    // ───────────── signed-in pages ─────────────
    assert!(matches!(err(t.call(Some(&nobody), "GET", "/catalog").await), Error::Forbidden(_)));
    let cat = t.page(Some(&chen), "/catalog").await;
    let titles: BTreeSet<String> = cat["courses"].as_array().unwrap().iter().map(|c| c["title"].as_str().unwrap().to_string()).collect();
    assert_eq!(titles, BTreeSet::from(["Rust Basics".into(), "Rust Advanced".into(), "Invite Only Workshop".into()]));
    let mine = cat["courses"].as_array().unwrap().iter().find(|c| c["title"] == json!("Rust Basics")).unwrap();
    assert_eq!(mine["my_enrollment"]["status"], json!("Active"));
    assert_eq!(cat["learning_paths"][0]["title"], json!("Rustacean"));
    let page = t.page(Some(&chen), "/courses/rust-basics").await["course"].clone();
    assert_eq!(page["next_lesson"]["id"], json!(l1.to_string()));
    assert_eq!(page["can_enroll"], json!(false));
    assert!(page["upcoming_sessions"].as_array().unwrap().is_empty(), "Chen is in no cohort");
    let adv = t.page(Some(&chen), "/courses/rust-advanced").await["course"].clone();
    assert!(adv["enroll_blockers"][0].as_str().unwrap().contains("Rust Basics"));
    assert!(matches!(err(t.call(Some(&chen), "GET", "/courses/public-draft").await), Error::NotFound(_)));
    assert_eq!(t.page(Some(&teacher), "/courses/public-draft").await["course"]["is_author"], json!(true));
    let outsider = &losers[1];
    assert!(matches!(err(t.call(Some(outsider), "GET", &format!("/lessons/{l2}")).await), Error::NotFound(_)), "not enrolled, not a preview");
    assert_eq!(t.page(Some(outsider), &format!("/lessons/{l1}")).await["lesson"]["content"], json!("# Welcome\nWhat we will build."));
    let quiz_state = t.page(Some(&chen), &format!("/lessons/{l4}")).await["quiz"].clone();
    assert_eq!((quiz_state["attempts_used"].clone(), quiz_state["attempts_left"].clone(), quiz_state["passed"].clone()), (json!(3), json!(0), json!(false)));
    let file = served(&t.k, t.tenant, t.call(Some(&chen), "GET", &format!("/lessons/{l3}/file")).await.expect("lesson file")).await;
    assert_eq!((file.content_type.as_str(), file.body.as_slice()), ("application/pdf", PDF));

    t.sql("update e_lms_enrollment set enrolled_on = enrolled_on - 30 where tenant_id = $1 and id = $2", echen).await;
    let dash = t.page(Some(&chen), "/dashboard").await;
    let owed = &dash["due_assignments"][0];
    assert_eq!((owed["title"].clone(), owed["status"].clone(), owed["overdue"].clone()), (json!("Borrow checker essay"), json!("Not Submitted"), json!(true)));
    assert_eq!(owed["due_date"], json!((today - chrono::Duration::days(23)).to_string()));
    assert_eq!(t.page(Some(&chen), &format!("/lessons/{l5}")).await["assignment"]["can_submit"], json!(true));
    let dash = t.page(Some(&asha), "/dashboard").await;
    assert_eq!(dash["courses"].as_array().unwrap().len(), 2);
    assert_eq!(dash["courses"][1]["certificate"]["number"], json!(number), "completed courses come last");
    assert_eq!(dash["certificates"].as_array().unwrap().len(), 1);
    assert_eq!((dash["learning_paths"][0]["completed"].clone(), dec(&dash["learning_paths"][0]["progress_percent"])), (json!(1), n("50")));
    let sessions = t.page(Some(&winner), "/dashboard").await["upcoming_sessions"].clone();
    let kickoff = sessions.as_array().unwrap().iter().find(|s| s["title"] == json!("Kick-off")).expect("the cohort's next session");
    assert_eq!(kickoff["join_url"], json!("https://meet.acme.test/kickoff"));
    assert_eq!(kickoff["time_zone"], json!("Europe/Berlin"));

    let teaching = t.page(Some(&teacher), "/teaching").await;
    let b = teaching["courses"].as_array().unwrap().iter().find(|c| c["title"] == json!("Rust Basics") && c["status"] == json!("Published")).unwrap();
    assert_eq!((b["enrolled"].clone(), b["completed"].clone(), dec(&b["completion_rate"])), (json!(4), json!(1), n("25")));
    let roster = t.page(Some(&teacher), &format!("/teaching/courses/{basics_id}/roster")).await;
    assert_eq!((roster["enrolled"].clone(), roster["learners"].as_array().unwrap().len()), (json!(4), 5));
    let asha_row = roster["learners"].as_array().unwrap().iter().find(|r| r["learner"] == json!("asha@learn.test")).unwrap();
    assert_eq!((dec(&asha_row["progress_percent"]), asha_row["certificate"].clone(), asha_row["quizzes_passed"].clone()), (n("100"), json!(number), json!(1)));
    assert!(matches!(err(t.call(Some(&stranger), "GET", &format!("/teaching/courses/{basics_id}/roster")).await), Error::Forbidden(_)));

    // ───────────── the public site ─────────────
    let public = t.page(None, "/courses").await;
    let titles: BTreeSet<String> = public["courses"].as_array().unwrap().iter().map(|c| c["title"].as_str().unwrap().to_string()).collect();
    assert_eq!(titles, BTreeSet::from(["Rust Basics".into(), "Invite Only Workshop".into()]), "only public, published courses");
    let first = t.page(None, "/courses?limit=1").await;
    assert_eq!(first["courses"].as_array().unwrap().len(), 1);
    let cursor = first["next_cursor"].as_str().expect("a second page").to_string();
    let second = t.page(None, &format!("/courses?limit=1&cursor={cursor}")).await;
    assert_eq!(second["courses"].as_array().unwrap().len(), 1);
    assert_ne!(second["courses"][0]["id"], first["courses"][0]["id"]);
    assert!(second["next_cursor"].is_null());
    assert_eq!(t.page(None, "/courses?tag=rust").await["courses"][0]["title"], json!("Rust Basics"));
    assert_eq!(t.page(None, "/courses?q=invite").await["courses"][0]["title"], json!("Invite Only Workshop"));
    let cats = t.page(None, "/categories").await;
    assert_eq!(cats["categories"].as_array().unwrap().len(), 2);
    let course_page = t.page(None, "/courses/rust-basics").await["course"].clone();
    assert_eq!(course_page["instructors"], json!(["Tara Teacher"]));
    assert_eq!(course_page["chapters"].as_array().unwrap().len(), 2);
    let outline_text = course_page["chapters"].to_string();
    assert!(!outline_text.contains("What we will build") && !outline_text.contains("\"quiz\""), "the public outline has titles, not content");
    assert_eq!(course_page["cohorts"][0]["places"]["free"], json!(0));
    for hidden in ["/courses/rust-advanced", "/courses/public-draft", "/courses/no-such-course", "/courses/Not_A_Slug"] {
        assert!(matches!(err(t.call(None, "GET", hidden).await), Error::NotFound(_)), "{hidden}");
    }
    let preview = t.page(None, &format!("/courses/rust-basics/lessons/{l1}")).await;
    assert_eq!(preview["lesson"]["content"], json!("# Welcome\nWhat we will build."));
    assert!(matches!(err(t.call(None, "GET", &format!("/courses/rust-basics/lessons/{l2}")).await), Error::NotFound(_)));
    assert!(matches!(err(t.call(None, "GET", &format!("/courses/rust-basics/lessons/{}", adv_lessons[0])).await), Error::NotFound(_)));
    let public_file = served(&t.k, t.tenant, t.call(None, "GET", &format!("/courses/rust-basics/lessons/{l3}/file")).await.expect("preview file")).await;
    assert_eq!(public_file.body.as_slice(), PDF);
    assert!(matches!(err(t.call(None, "POST", "/courses").await), Error::NotFound(_)));

    let verified = t.page(None, &format!("/certificates/{code}")).await["certificate"].clone();
    assert_eq!(
        (verified["valid"].clone(), verified["learner_name"].clone(), verified["course_title"].clone()),
        (json!(true), json!("Asha Rao"), json!("Rust Basics"))
    );
    assert_eq!(verified["number"], json!(number));
    let typed = code.to_lowercase().replace('-', " ");
    assert_eq!(t.page(None, &format!("/certificates/{typed}")).await["certificate"]["number"], json!(number), "codes are forgiving to type");
    for bad in ["not-a-code", "0000-0000-0000-0000-0000-0000-0000-0000"] {
        assert!(matches!(err(t.call(None, "GET", &format!("/certificates/{bad}")).await), Error::NotFound(_)));
    }
    let view = t.call(None, "GET", &format!("/certificates/{code}/view")).await.expect("certificate page");
    assert!(view.content_type.starts_with("text/html"));
    assert!(view.headers.iter().any(|(h, v)| h == "content-security-policy" && v.contains("default-src 'none'")));
    let html = String::from_utf8(view.body).unwrap();
    assert!(html.contains("Asha Rao") && html.contains(&code) && html.contains("Head of Learning"));

    // ───────────── reports ─────────────
    let completion = t.report(&manager, "lms_course_completion", &[]).await;
    let by_title = |rows: &Value, title: &str| {
        rows["rows"].as_array().unwrap().iter().find(|r| r["course_title"] == json!(title)).cloned().unwrap_or_else(|| panic!("{title}"))
    };
    let rb = by_title(&completion, "Rust Basics");
    assert_eq!(
        (rb["enrolled"].clone(), rb["active"].clone(), rb["completed"].clone(), rb["withdrawn"].clone(), rb["certificates"].clone()),
        (json!(4), json!(3), json!(1), json!(1), json!(1))
    );
    assert_eq!((dec(&rb["completion_rate"]), dec(&rb["average_progress"])), (n("25"), n("25")));
    assert_eq!(dec(&by_title(&completion, "Invite Only Workshop")["completion_rate"]), n("100"));
    assert_eq!(by_title(&completion, "Rust Advanced")["completed"], json!(0));
    assert_eq!((completion["totals"]["enrolled"].clone(), completion["totals"]["completed"].clone()), (json!(6), json!(2)));
    assert_eq!(dec(&completion["totals"]["completion_rate"]), n("33.33"));

    let scores = t.report(&teacher, "lms_quiz_scores", &[("course", basics_id.to_string())]).await;
    let s0 = &scores["rows"][0];
    assert_eq!((s0["attempts"].clone(), s0["learners"].clone(), s0["learners_passed"].clone()), (json!(7), json!(3), json!(1)));
    assert_eq!((dec(&s0["average"]), dec(&s0["lowest"]), dec(&s0["highest"]), dec(&s0["pass_rate"])), (n("27.14"), n("0"), n("70"), n("14.29")));
    let buckets: Vec<i64> = ["pct_0_10", "pct_10_20", "pct_20_30", "pct_30_40", "pct_40_50", "pct_50_60", "pct_60_70", "pct_70_80", "pct_80_90", "pct_90_100"]
        .iter()
        .map(|b| s0[*b].as_i64().unwrap())
        .collect();
    assert_eq!(buckets, vec![3, 0, 1, 0, 1, 0, 1, 1, 0, 0]);
    let span = |from: chrono::NaiveDate, to: chrono::NaiveDate| vec![("from_date", from.to_string()), ("to_date", to.to_string())];
    let todays = t.report(&manager, "lms_quiz_scores", &span(today, today)).await;
    assert_eq!(todays["rows"][0]["attempts"], json!(7), "submitted today, in the workspace's time zone");
    let tomorrow = today + chrono::Duration::days(1);
    assert!(t.report(&manager, "lms_quiz_scores", &span(tomorrow, tomorrow)).await["rows"].as_array().unwrap().is_empty());

    let own = t.report(&asha, "lms_learner_progress", &[]).await;
    assert_eq!(own["rows"].as_array().unwrap().len(), 2);
    assert!(own["rows"].as_array().unwrap().iter().all(|r| r["learner"] == json!("asha@learn.test")), "learners see only themselves");
    let all = t.report(&manager, "lms_learner_progress", &[("course", basics_id.to_string())]).await;
    assert_eq!(all["rows"].as_array().unwrap().len(), 5);
    let overdue = t.report(&manager, "lms_overdue_assignments", &[]).await;
    assert_eq!(overdue["rows"].as_array().unwrap().len(), 1);
    let o = &overdue["rows"][0];
    assert_eq!((o["learner"].clone(), o["days_overdue"].clone(), o["status"].clone()), (json!("chen@learn.test"), json!(23), json!("Not Submitted")));
    assert_eq!(t.report(&chen, "lms_overdue_assignments", &[]).await["rows"].as_array().unwrap().len(), 1);
    assert!(t.report(&asha, "lms_overdue_assignments", &[]).await["rows"].as_array().unwrap().is_empty());

    // ───────────── revocation ─────────────
    assert!(t.try_act(&teacher, "LmsCertificate", cert_id, "revoke", json!({"reason": "?"})).await.is_err(), "instructors cannot revoke");
    assert!(field_error(t.try_act(&manager, "LmsCertificate", cert_id, "revoke", json!({})).await, "reason").contains("why"));
    t.act(&manager, "LmsCertificate", cert_id, "revoke", json!({"reason": "Issued by mistake"})).await;
    let revoked = t.page(None, &format!("/certificates/{code}")).await["certificate"].clone();
    assert_eq!((revoked["valid"].clone(), revoked["status"].clone()), (json!(false), json!("Revoked")));
    assert_eq!(t.notes(&asha, "Certificate revoked").await, 1);
    assert!(k.registry.schema(tenant).await.unwrap().entity("Communication").is_none(), "without Mail, notifications stay in-app");

    // ───────────── a workspace with the Mail app: emails as Communications ─────────────
    let tenant2 = k
        .create_tenant(NewTenant {
            slug: "mailco".into(),
            name: "Mail Co".into(),
            admin_email: "admin@mail.test".into(),
            admin_password: PW.into(),
            admin_name: None,
            packages: vec!["lms".into(), "comms".into()],
            settings: None,
        })
        .await
        .expect("second tenant");
    let s2 = k.login("mailco", "admin@mail.test", PW).await.expect("login");
    let admin2 = k.load_ctx(tenant2, s2.user, Some(s2.token_version), "it".into()).await.expect("ctx");
    let t2 = T { k: k.clone(), tenant: tenant2, admin: admin2.clone(), site };
    let pupil = t2.user("pupil@mail.test", "Pia Pupil", "Learner").await;
    let pupil2 = t2.user("pupil2@mail.test", "Paul Pupil", "Learner").await;
    let c2 = uid(&t2.insert(&admin2, "LmsCourse", json!({"title": "Safety Basics", "visibility": "Public"})).await);
    t2.chapter(&admin2, c2, "Intro", &[json!({"title": "Why safety"})]).await;
    t2.update(&admin2, "LmsCourse", c2, json!({"status": "Published"})).await;
    assert_eq!(t2.page(None, "/courses").await["courses"][0]["title"], json!("Safety Basics"), "each workspace has its own catalog");
    assert!(matches!(err(t2.call(None, "GET", &format!("/certificates/{code}")).await), Error::NotFound(_)), "another workspace's code is unknown here");
    t2.insert(&pupil, "LmsEnrollment", json!({"course": c2})).await;
    let mails = t2.list(&admin2, "Communication", json!({"recipients": "pupil@mail.test"})).await.unwrap();
    assert_eq!(mails.len(), 1);
    assert_eq!(
        (mails[0]["subject"].clone(), mails[0]["channel"].clone(), mails[0]["reference_entity"].clone()),
        (json!("Enrolled: Safety Basics"), json!("Email"), json!("LmsEnrollment"))
    );
    assert_eq!(t2.notes(&pupil, "Enrolled: Safety Basics").await, 1, "and in-app as well");
    t2.insert(&admin2, "LmsSettings", json!({"email_notifications": false})).await;
    t2.insert(&pupil2, "LmsEnrollment", json!({"course": c2})).await;
    assert!(t2.list(&admin2, "Communication", json!({"recipients": "pupil2@mail.test"})).await.unwrap().is_empty(), "emails can be switched off");
}

/// The workspace's receipts of operations: (caller, capability, key, actor), oldest first.
async fn receipts_of(t: &T) -> Vec<(Option<String>, String, String, Option<Uuid>)> {
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query_as("select caller, capability, effect_key, actor from logic_effect order by created_at, effect_key").fetch_all(&mut *tx).await.unwrap()
}

#[test]
fn scorm_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scorm()).await.unwrap() });
}

/// A package (a zip) with these files.
fn package(files: &[(&str, &str)]) -> Vec<u8> {
    use std::io::Write;
    let mut out = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, body) in files {
        out.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
        out.write_all(body.as_bytes()).unwrap();
    }
    out.finish().unwrap().into_inner()
}

const MANIFEST_12: &str = r#"<?xml version="1.0"?>
<manifest identifier="rust" xmlns="http://www.imsproject.org/xsd/imscp_rootv1p1p2" xmlns:adlcp="http://www.adlnet.org/xsd/adlcp_rootv1p2">
  <metadata><schema>ADL SCORM</schema><schemaversion>1.2</schemaversion></metadata>
  <organizations default="o"><organization identifier="o"><title>Rust</title>
    <item identifier="i" identifierref="r"><title>Ownership</title><adlcp:masteryscore>80</adlcp:masteryscore></item>
  </organization></organizations>
  <resources><resource identifier="r" type="webcontent" adlcp:scormtype="sco" href="index.html"><file href="index.html"/></resource></resources>
</manifest>"#;

const MANIFEST_2004: &str = r#"<?xml version="1.0"?>
<manifest identifier="b" xmlns="http://www.imsglobal.org/xsd/imscp_v1p1" xmlns:adlcp="http://www.adlnet.org/xsd/adlcp_v1p3">
  <metadata><schema>ADL SCORM</schema><schemaversion>2004 4th Edition</schemaversion></metadata>
  <organizations default="o"><organization identifier="o"><item identifier="i" identifierref="r"><title>Borrowing</title></item></organization></organizations>
  <resources><resource identifier="r" type="webcontent" adlcp:scormType="sco" href="story.html"/></resources>
</manifest>"#;

/// A SCORM 1.2 lesson and a SCORM 2004 one: allowed in Learn Settings, served to enrolled learners
/// only, resumed from what the package saved, completed when the package says passed.
async fn scorm() {
    let url = std::env::var("FERRUM_LMS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_lms_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 16, ..Default::default() }).await.expect("connect");
    reset(&db).await;
    ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_lms::packages().expect("app packages").into_iter().filter(|p| !CONNECTORS.contains(&p.name())));
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    let lms_packages: Vec<String> = ferrum_app_lms::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("lms", &lms_packages, ferrum_app_lms::register);
    hooks.own("lms", &lms_packages);
    let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
    k.set_file_store(Arc::new(MemFiles(Mutex::new(HashMap::new()))));
    ferrum_domain::maintenance(&k).await.expect("domain maintenance");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "scorm".into(),
            name: "Scorm Academy".into(),
            admin_email: "admin@scorm.test".into(),
            admin_password: PW.into(),
            admin_name: None,
            packages: vec!["lms".into()],
            settings: Some(json!({"fiscal_year_start_month": 4, "timezone": "Europe/Berlin"})),
        })
        .await
        .expect("tenant");
    let session = k.login("scorm", "admin@scorm.test", PW).await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let site = k.hooks.site("lms").cloned().expect("site registered");
    let t = T { k: k.clone(), tenant, admin, site };
    let manager = t.user("manager@scorm.test", "Mona Manager", "LMS Manager").await;
    let teacher = t.user("teacher@scorm.test", "Tara Teacher", "Instructor").await;
    let asha = t.user("asha@scorm.test", "Asha Rao", "Learner").await;
    let ben = t.user("ben@scorm.test", "Ben Okafor", "Learner").await;

    let course = uid(&t.insert(&teacher, "LmsCourse", json!({"title": "Rust Packages", "instructors": [{"instructor": "teacher@scorm.test"}]})).await);
    let (chapter, lessons) = t.chapter(&teacher, course, "Start", &[json!({"title": "Welcome"})]).await;
    let zip12 = package(&[
        ("imsmanifest.xml", MANIFEST_12),
        ("index.html", "<script src=\"js/app.js\"></script><h1>Ownership</h1>"),
        ("js/app.js", "API.LMSInitialize('')"),
    ]);
    let file12 = vid(&t.k.store_file(&teacher, None, "rust.zip", "application/zip", &zip12).await.expect("upload")["id"]);
    let scorm_lesson =
        |title: &str, file: Uuid| json!({"title": title, "chapter": chapter.to_string(), "lesson_type": "SCORM", "package_file": format!("/files/{file}")});

    // ───────────── packages wait for Learn Settings; what cannot play is refused ─────────────
    let refused = t.try_insert(&teacher, "LmsLesson", scorm_lesson("Ownership", file12)).await;
    assert!(field_error(refused, "lesson_type").contains("SCORM packages are not allowed"), "off until an LMS manager allows them");
    t.insert(&manager, "LmsSettings", json!({"allow_packages": true})).await;
    let no_manifest = vid(&t.k.store_file(&teacher, None, "site.zip", "application/zip", &package(&[("index.html", "")])).await.expect("upload")["id"]);
    assert!(field_error(t.try_insert(&teacher, "LmsLesson", scorm_lesson("Broken", no_manifest)).await, "package_file").contains("imsmanifest.xml"));
    let pdf = vid(&t.k.store_file(&teacher, None, "notes.pdf", "application/pdf", PDF).await.expect("upload")["id"]);
    assert!(field_error(t.try_insert(&teacher, "LmsLesson", scorm_lesson("Not a zip", pdf)).await, "package_file").contains("not a zip"));
    let first = t.insert(&teacher, "LmsLesson", scorm_lesson("Ownership", file12)).await;
    assert_eq!(
        (first["package_standard"].clone(), first["package_launch"].clone(), dec(&first["package_mastery_score"])),
        (json!("SCORM 1.2"), json!("index.html"), n("80"))
    );
    let first = uid(&first);
    let zip2004 = package(&[("imsmanifest.xml", MANIFEST_2004), ("story.html", "<h1>Borrowing</h1>")]);
    let file2004 = vid(&t.k.store_file(&teacher, None, "borrow.zip", "application/zip", &zip2004).await.expect("upload")["id"]);
    let second = uid(&t.insert(&teacher, "LmsLesson", scorm_lesson("Borrowing", file2004)).await);
    assert_eq!(t.get("LmsLesson", second).await["package_standard"], json!("SCORM 2004"));
    t.update(&teacher, "LmsCourse", course, json!({"status": "Published"})).await;
    let enrolment = uid(&t.insert(&asha, "LmsEnrollment", json!({"course": course.to_string()})).await);

    // ───────────── the player gets the package; only those who may open the lesson get its files ─────────────
    let view = t.page(Some(&asha), &format!("lessons/{first}")).await;
    let launch = format!("/api/app/lms/lessons/{first}/package/{file12}/index.html");
    assert_eq!(
        (view["scorm"]["version"].clone(), view["scorm"]["launch_url"].clone(), view["scorm"]["saved"].clone()),
        (json!("1.2"), json!(launch), Value::Null)
    );
    assert_eq!(view["scorm"]["learner"], json!({"id": "asha@scorm.test", "name": "Asha Rao"}));
    let file = |user: &Ctx, path: String| {
        let t = &t;
        let user = user.clone();
        async move { t.call(Some(&user), "GET", &path).await }
    };
    let r = file(&asha, format!("lessons/{first}/package/{file12}/index.html")).await.expect("the launch file");
    assert_eq!((r.status, r.content_type.as_str()), (200, "text/html; charset=utf-8"));
    assert!(String::from_utf8_lossy(&r.body).contains("<h1>Ownership</h1>"));
    let header = |r: &SiteResponse, name: &str| r.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()).unwrap_or_default();
    assert!(header(&r, "content-security-policy").contains("frame-ancestors 'self'") && header(&r, "x-content-type-options") == "nosniff");
    let js = file(&asha, format!("lessons/{first}/package/{file12}/js/app.js")).await.expect("a script of the package");
    assert_eq!((js.content_type.as_str(), js.body.as_slice()), ("text/javascript; charset=utf-8", &b"API.LMSInitialize('')"[..]));
    for path in [
        format!("lessons/{first}/package/{file12}/missing.html"),
        format!("lessons/{first}/package/{file12}/../index.html"),
        format!("lessons/{first}/package/{file2004}/story.html"),
        format!("lessons/{}/package/{file12}/index.html", lessons[0]),
    ] {
        assert!(matches!(err(file(&asha, path.clone()).await), Error::NotFound(_)), "{path}");
    }
    assert!(matches!(err(file(&ben, format!("lessons/{first}/package/{file12}/index.html")).await), Error::NotFound(_)), "not enrolled");
    assert!(file(&teacher, format!("lessons/{first}/package/{file12}/index.html")).await.is_ok(), "its instructor previews it");

    // ───────────── what the package saves is resumed; only passing completes the lesson ─────────────
    assert!(
        err(t.try_act(&asha, "LmsEnrollment", enrolment, "complete_lesson", json!({"lesson": first.to_string()})).await).to_string().contains("quiz lessons")
    );
    let partway = json!({"core": {"lesson_status": "incomplete", "lesson_location": "page-3", "total_time": "0000:05:00"}, "suspend_data": "p3;q1=b"});
    let saved = t.act(&asha, "LmsEnrollment", enrolment, "scorm_commit", json!({"lesson": first.to_string(), "cmi": partway})).await;
    assert_eq!((saved["status"].clone(), saved["completed"].clone()), (json!("Incomplete"), json!(false)));
    let resumed = t.page(Some(&asha), &format!("lessons/{first}")).await;
    assert_eq!((resumed["scorm"]["saved"]["cmi"]["suspend_data"].clone(), resumed["completed"].clone()), (json!("p3;q1=b"), json!(false)));
    assert!(t.try_act(&ben, "LmsEnrollment", enrolment, "scorm_commit", json!({"lesson": first.to_string(), "cmi": {}})).await.is_err(), "not his enrolment");
    assert!(
        field_error(t.try_act(&asha, "LmsEnrollment", enrolment, "scorm_commit", json!({"lesson": lessons[0].to_string(), "cmi": {}})).await, "lesson")
            .contains("not a SCORM lesson")
    );
    let huge = json!({"suspend_data": "x".repeat(1 << 20)});
    assert!(
        field_error(t.try_act(&asha, "LmsEnrollment", enrolment, "scorm_commit", json!({"lesson": first.to_string(), "cmi": huge})).await, "cmi")
            .contains("larger")
    );
    let passed = json!({"core": {"lesson_status": "passed", "score": {"raw": "45", "min": "0", "max": "50"}, "total_time": "0000:12:30"}, "suspend_data": ""});
    let done = t.act(&asha, "LmsEnrollment", enrolment, "scorm_commit", json!({"lesson": first.to_string(), "cmi": passed})).await;
    assert_eq!((done["status"].clone(), dec(&done["score_percent"]), done["completed"].clone()), (json!("Passed"), n("90"), json!(true)));
    let e = t.get("LmsEnrollment", enrolment).await;
    assert_eq!((dec(&e["progress_percent"]), e["completed_lessons"].clone()), (n("33.33"), json!(1)), "one of three lessons");
    let rows = t.list(&asha, "LmsPackageProgress", json!({})).await.expect("her own progress");
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0]["status"].clone(), rows[0]["total_seconds"].clone(), rows[0]["commits"].clone()), (json!("Passed"), json!(750), json!(2)));
    assert_eq!(t.list(&ben, "LmsPackageProgress", json!({})).await.expect("his own").len(), 0, "nobody else's");
    let via = t.list(&t.admin, "LmsLessonProgress", json!({"lesson": first.to_string()})).await.unwrap();
    assert_eq!(via[0]["completed_via"], json!("SCORM"));
    for who in [&asha, &t.admin] {
        let r = t.try_insert(who, "LmsPackageProgress", json!({"enrollment": enrolment.to_string(), "lesson": second.to_string()})).await;
        assert!(r.is_err(), "only the player writes it, not even the administrator: {r:?}");
    }

    // ───────────── SCORM 2004: completed but failed is not done; passed is ─────────────
    let failed = json!({"completion_status": "completed", "success_status": "failed", "score": {"scaled": "0.4"}, "total_time": "PT20M"});
    let r = t.act(&asha, "LmsEnrollment", enrolment, "scorm_commit", json!({"lesson": second.to_string(), "cmi": failed})).await;
    assert_eq!((r["status"].clone(), dec(&r["score_percent"]), r["completed"].clone()), (json!("Failed"), n("40"), json!(false)));
    let passed = json!({"completion_status": "completed", "success_status": "passed", "score": {"scaled": "0.85"}, "total_time": "PT31M"});
    let r = t.act(&asha, "LmsEnrollment", enrolment, "scorm_commit", json!({"lesson": second.to_string(), "cmi": passed})).await;
    assert_eq!((r["status"].clone(), r["completed"].clone()), (json!("Passed"), json!(true)));
    assert_eq!(dec(&t.get("LmsEnrollment", enrolment).await["progress_percent"]), n("66.67"));

    // ───────────── a new package is a new address; the old one stops ─────────────
    let zip_v2 = package(&[("imsmanifest.xml", MANIFEST_12), ("index.html", "<h1>Ownership, second edition</h1>")]);
    let file_v2 = vid(&t.k.store_file(&teacher, None, "rust-v2.zip", "application/zip", &zip_v2).await.expect("upload")["id"]);
    t.update(&teacher, "LmsLesson", first, json!({"package_file": format!("/files/{file_v2}")})).await;
    assert!(matches!(err(file(&asha, format!("lessons/{first}/package/{file12}/index.html")).await), Error::NotFound(_)));
    let r = file(&asha, format!("lessons/{first}/package/{file_v2}/index.html")).await.expect("the new package");
    assert!(String::from_utf8_lossy(&r.body).contains("second edition"));

    // ───────────── an xAPI package: its statements and state, as the signed-in learner only ─────────────
    let tincan = r#"<?xml version="1.0"?><tincan xmlns="http://projecttincan.com/tincan.xsd"><activities>
      <activity id="https://acme.test/lifetimes" type="http://adlnet.gov/expapi/activities/course"><name>Lifetimes</name><launch lang="und">story.html</launch></activity>
    </activities></tincan>"#;
    let zip_x = package(&[("tincan.xml", tincan), ("story.html", "<h1>Lifetimes</h1>")]);
    let file_x = vid(&t.k.store_file(&teacher, None, "lifetimes.zip", "application/zip", &zip_x).await.expect("upload")["id"]);
    let as_scorm = json!({"title": "Wrong kind", "chapter": chapter.to_string(), "lesson_type": "SCORM", "package_file": format!("/files/{file_x}")});
    assert!(field_error(t.try_insert(&teacher, "LmsLesson", as_scorm).await, "package_file").contains("imsmanifest.xml"), "an xAPI package is not SCORM");
    let third = t
        .insert(
            &teacher,
            "LmsLesson",
            json!({"title": "Lifetimes", "chapter": chapter.to_string(), "lesson_type": "xAPI", "package_file": format!("/files/{file_x}")}),
        )
        .await;
    assert_eq!(
        (third["package_standard"].clone(), third["package_launch"].clone(), third["package_activity"].clone()),
        (json!("xAPI"), json!("story.html"), json!("https://acme.test/lifetimes"))
    );
    let third = uid(&third);
    let view = t.page(Some(&asha), &format!("lessons/{third}")).await["xapi"].clone();
    assert_eq!((view["endpoint"].clone(), view["registration"].clone()), (json!(format!("/api/app/lms/xapi/{third}/")), json!(enrolment.to_string())));
    assert_eq!(view["actor"]["mbox"], json!("mailto:asha@scorm.test"));
    let x = |path: &str| format!("xapi/{third}/{path}");
    let about = t.send(&asha, "GET", &x("about"), b"", &[]).await.expect("about");
    assert_eq!(serde_json::from_slice::<Value>(&about.body).unwrap(), json!({"version": ["1.0.3"]}));
    let me = json!({"objectType": "Agent", "mbox": "mailto:asha@scorm.test"});
    let statement = |verb: &str, result: Value| {
        json!({"actor": me, "verb": {"id": format!("http://adlnet.gov/expapi/verbs/{verb}")}, "object": {"id": "https://acme.test/lifetimes"},
               "result": result, "context": {"registration": enrolment.to_string()}})
    };
    let body = |v: &Value| serde_json::to_vec(v).unwrap();
    let r = t.send(&asha, "POST", &x("statements"), &body(&statement("attempted", json!({}))), &[("content-type", "application/json")]).await.expect("posted");
    let ids: Vec<String> = serde_json::from_slice(&r.body).unwrap();
    assert_eq!((r.status, ids.len(), header(&r, "x-experience-api-version")), (200, 1, "1.0.3".to_string()));
    let progress = || {
        let t = &t;
        async move { t.list(&t.admin, "LmsPackageProgress", json!({"lesson": third.to_string()})).await.unwrap() }
    };
    assert_eq!(progress().await[0]["status"], json!("Incomplete"));
    let mut ben_said = statement("passed", json!({}));
    ben_said["actor"]["mbox"] = json!("mailto:ben@scorm.test");
    assert!(matches!(err(t.send(&asha, "POST", &x("statements"), &body(&ben_said), &[]).await), Error::Forbidden(_)), "statements about someone else");
    assert!(matches!(err(t.send(&ben, "POST", &x("statements"), &body(&ben_said), &[]).await), Error::NotFound(_)), "not enrolled");

    // A put is at its id: once, again the same, never differently.
    let at = Uuid::now_v7();
    let put = |v: &Value| {
        let t = &t;
        let (asha, path, v) = (asha.clone(), x(&format!("statements?statementId={at}")), body(v));
        async move { t.send(&asha, "PUT", &path, &v, &[]).await }
    };
    let progressed = statement("progressed", json!({"score": {"scaled": 0.5}}));
    assert_eq!(put(&progressed).await.expect("put").status, 204);
    assert_eq!(put(&progressed).await.expect("the same again").status, 204);
    assert!(matches!(err(put(&statement("progressed", json!({"score": {"scaled": 0.6}}))).await), Error::Conflict(_)));

    // State: put, read with its tag, merge, guard, list, delete.
    // Query values reach the endpoint decoded, as here.
    let agent = r#"{"mbox":"mailto:asha@scorm.test"}"#;
    let doc = |id: &str| x(&format!("activities/state?activityId=https://acme.test/lifetimes&agent={agent}&stateId={id}"));
    let r = t.send(&asha, "PUT", &doc("resume"), br#"{"slide":3}"#, &[("content-type", "application/json")]).await.expect("put state");
    assert_eq!(r.status, 204);
    let got = t.send(&asha, "GET", &doc("resume"), b"", &[]).await.expect("get state");
    assert_eq!((got.body.as_slice(), got.content_type.as_str()), (&br#"{"slide":3}"#[..], "application/json"));
    let tag = header(&got, "etag");
    t.send(&asha, "POST", &doc("resume"), br#"{"seen":[1,2,3]}"#, &[("content-type", "application/json")]).await.expect("merged");
    let merged: Value = serde_json::from_slice(&t.send(&asha, "GET", &doc("resume"), b"", &[]).await.unwrap().body).unwrap();
    assert_eq!(merged, json!({"slide": 3, "seen": [1, 2, 3]}));
    assert!(matches!(err(t.send(&asha, "PUT", &doc("resume"), b"{}", &[("if-match", &tag)]).await), Error::Conflict(_)), "it changed since that tag");
    assert!(matches!(err(t.send(&asha, "PUT", &doc("resume"), b"{}", &[("if-none-match", "*")]).await), Error::Conflict(_)), "it exists");
    t.send(&asha, "PUT", &doc("bookmark"), b"slide-9", &[("content-type", "text/plain")]).await.expect("a text document");
    let list = x(&format!("activities/state?activityId=https://acme.test/lifetimes&agent={agent}"));
    let ids: Value = serde_json::from_slice(&t.send(&asha, "GET", &list, b"", &[]).await.unwrap().body).unwrap();
    assert_eq!(ids, json!(["bookmark", "resume"]));
    t.send(&asha, "DELETE", &doc("bookmark"), b"", &[]).await.expect("deleted");
    assert!(matches!(err(t.send(&asha, "GET", &doc("bookmark"), b"", &[]).await), Error::NotFound(_)));
    let bens = x("activities/state?activityId=https://acme.test/lifetimes&agent={\"mbox\":\"mailto:ben@scorm.test\"}&stateId=resume");
    assert!(matches!(err(t.send(&asha, "GET", &bens, b"", &[]).await), Error::Forbidden(_)), "nobody else's state");

    // Passed completes the lesson; a later failure keeps the completion; voided statements leave the list.
    let passed = statement("passed", json!({"score": {"scaled": 0.9}, "duration": "PT25M"}));
    t.send(&asha, "POST", &x("statements"), &body(&passed), &[]).await.expect("passed");
    let p = &progress().await[0];
    assert_eq!((p["status"].clone(), dec(&p["score_percent"]), p["total_seconds"].clone()), (json!("Passed"), n("90"), json!(1500)));
    let via = t.list(&t.admin, "LmsLessonProgress", json!({"lesson": third.to_string()})).await.unwrap();
    assert_eq!(via[0]["completed_via"], json!("xAPI"));
    assert_eq!(dec(&t.get("LmsEnrollment", enrolment).await["progress_percent"]), n("75"), "three of four lessons");
    t.send(&asha, "POST", &x("statements"), &body(&statement("failed", json!({"score": {"scaled": 0.2}}))), &[]).await.expect("a failed retake");
    assert_eq!(progress().await[0]["status"], json!("Passed"), "once done, it stays done");
    let void = json!({"actor": me, "verb": {"id": "http://adlnet.gov/expapi/verbs/voided"}, "object": {"objectType": "StatementRef", "id": at.to_string()}});
    t.send(&asha, "POST", &x("statements"), &body(&void), &[]).await.expect("voided");
    let listed: Value = serde_json::from_slice(&t.send(&asha, "GET", &x("statements"), b"", &[]).await.unwrap().body).unwrap();
    let listed_ids: Vec<String> = listed["statements"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap().to_string()).collect();
    assert!(!listed_ids.contains(&at.to_string()) && listed_ids.len() == 4, "{listed_ids:?}");
    assert_eq!(listed["statements"][0]["verb"]["id"], json!("http://adlnet.gov/expapi/verbs/voided"), "newest first");
    let voided = t.send(&asha, "GET", &x(&format!("statements?voidedStatementId={at}")), b"", &[]).await.expect("still there, voided");
    assert_eq!(serde_json::from_slice::<Value>(&voided.body).unwrap()["id"], json!(at.to_string()));
    let again = t.send(&asha, "POST", &x("statements"), &body(&void), &[]).await.expect("voiding again is kept, as xAPI says");
    assert_eq!(again.status, 200);
    let void_the_void =
        json!({"actor": me, "verb": {"id": "http://adlnet.gov/expapi/verbs/voided"}, "object": {"objectType": "StatementRef", "id": listed_ids[0]}});
    t.send(&asha, "POST", &x("statements"), &body(&void_the_void), &[]).await.expect("kept");
    let listed: Value = serde_json::from_slice(&t.send(&asha, "GET", &x("statements"), b"", &[]).await.unwrap().body).unwrap();
    assert!(listed["statements"].as_array().unwrap().iter().any(|s| s["id"] == json!(listed_ids[0])), "a voiding statement is never voided");

    // An instructor's preview runs and keeps nothing.
    let before = t.count("select count(*) from lms_xapi_statement where tenant_id = $1 and lesson = $2 and $3 <> ''", third, "x").await;
    let mut tara = statement("passed", json!({}));
    tara["actor"]["mbox"] = json!("mailto:teacher@scorm.test");
    let r = t.send(&teacher, "POST", &x("statements"), &body(&tara), &[]).await.expect("a preview's statement");
    assert_eq!(r.status, 200);
    assert_eq!(t.count("select count(*) from lms_xapi_statement where tenant_id = $1 and lesson = $2 and $3 <> ''", third, "x").await, before);

    lti(&t, &manager, &teacher, &asha, &ben, course, chapter, enrolment).await;
}

/// An LTI 1.3 tool: registered, launched by OIDC with a signed id_token, sending a grade back with
/// an access token it got for a signed client assertion; that grade completes the lesson.
async fn lti(t: &T, manager: &Ctx, teacher: &Ctx, asha: &Ctx, ben: &Ctx, course: Uuid, chapter: Uuid, enrolment: Uuid) {
    use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
    use rsa::pkcs1::EncodeRsaPrivateKey;
    use rsa::pkcs8::{EncodePublicKey, LineEnding};
    let header = |r: &SiteResponse, name: &str| r.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()).unwrap_or_default();
    let query = |url: &str| -> HashMap<String, String> { url::Url::parse(url).unwrap().query_pairs().into_owned().collect() };

    // ───────────── a tool, registered once Learn has an issuer ─────────────
    let tool_key = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
    let tool_pem = tool_key.to_public_key().to_public_key_pem(LineEnding::LF).unwrap();
    let lab = json!({"tool_name": "Rust Lab", "login_url": "https://lab.test/login", "launch_url": "https://lab.test/launch", "sends_grades": true,
                     "public_key": tool_pem, "custom_parameters": "level=beginner"});
    assert!(field_error(t.try_insert(manager, "LmsLtiTool", lab.clone()).await, "tool_name").contains("Public URL"), "no issuer yet");
    let settings = uid(&t.list(manager, "LmsSettings", json!({})).await.unwrap()[0]);
    t.update(manager, "LmsSettings", settings, json!({"public_url": "https://academy.example"})).await;
    assert!(t.try_insert(teacher, "LmsLtiTool", lab.clone()).await.is_err(), "instructors read tools, LMS managers register them");
    let mut no_key = lab.clone();
    no_key["tool_name"] = json!("Keyless");
    no_key["public_key"] = Value::Null;
    assert!(field_error(t.try_insert(manager, "LmsLtiTool", no_key).await, "public_key").contains("public key"));
    let tool = t.insert(manager, "LmsLtiTool", lab).await;
    let client = tool["client_id"].as_str().unwrap().to_string();
    assert_eq!(
        (tool["platform_issuer"].clone(), tool["platform_auth_url"].clone(), tool["platform_jwks_url"].clone(), tool["platform_token_url"].clone()),
        (
            json!("https://academy.example"),
            json!("https://academy.example/api/app/lms/lti/auth"),
            json!("https://academy.example/api/site/scorm/lms/lti/jwks"),
            json!("https://academy.example/api/site/scorm/lms/lti/token")
        )
    );
    let lesson = uid(&t
        .insert(teacher, "LmsLesson", json!({"title": "Lab", "chapter": chapter.to_string(), "lesson_type": "LTI", "lti_tool": uid(&tool).to_string()}))
        .await);
    assert_eq!(t.page(Some(asha), &format!("lessons/{lesson}")).await["lti"]["launch_url"], json!(format!("/api/app/lms/lti/{lesson}/launch")));

    // ───────────── the launch: OIDC login at the tool, then Learn's signed id_token ─────────────
    let go = t.send(asha, "GET", &format!("lti/{lesson}/launch"), b"", &[]).await.expect("login initiation");
    assert_eq!(go.status, 302);
    let login = header(&go, "location");
    assert!(login.starts_with("https://lab.test/login?"), "{login}");
    let q = query(&login);
    assert_eq!(
        (q["iss"].as_str(), q["login_hint"].clone(), q["lti_message_hint"].clone(), q["client_id"].as_str(), q["target_link_uri"].as_str()),
        ("https://academy.example", asha.user.to_string(), lesson.to_string(), client.as_str(), "https://lab.test/launch")
    );
    assert!(matches!(err(t.send(ben, "GET", &format!("lti/{lesson}/launch"), b"", &[]).await), Error::NotFound(_)), "not enrolled");
    let auth = |hint: Uuid, redirect: &str, nonce: &str| {
        format!(
            "lti/auth?scope=openid&response_type=id_token&response_mode=form_post&prompt=none&client_id={client}&redirect_uri={redirect}\
             &login_hint={hint}&lti_message_hint={lesson}&state=st-1&nonce={nonce}"
        )
    };
    let page = t.send(asha, "GET", &auth(asha.user, "https://lab.test/launch", "n-1"), b"", &[]).await.expect("the launch");
    let html = String::from_utf8(page.body.clone()).unwrap();
    assert!(header(&page, "content-security-policy").contains("form-action https://lab.test;"));
    assert!(html.contains("action=\"https://lab.test/launch\"") && html.contains("name=\"state\" value=\"st-1\""));
    let id_token = html.split("name=\"id_token\" value=\"").nth(1).and_then(|r| r.split('"').next()).expect("an id_token").to_string();
    for (hint, redirect, nonce, why) in [
        (asha.user, "https://evil.test/launch", "n-2", "a redirect the tool did not register"),
        (asha.user, "https://lab.test/launch", "", "no nonce"),
        (ben.user, "https://lab.test/launch", "n-3", "a launch started for someone else"),
    ] {
        assert!(t.send(asha, "GET", &auth(hint, redirect, nonce), b"", &[]).await.is_err(), "{why}");
    }

    // The tool checks it against Learn's published keys.
    let jwks = t.page(None, "lti/jwks").await;
    let jwk: jsonwebtoken::jwk::Jwk = serde_json::from_value(jwks["keys"][0].clone()).unwrap();
    let mut v = Validation::new(Algorithm::RS256);
    v.set_audience(&[client.as_str()]);
    v.set_issuer(&["https://academy.example"]);
    let claims = jsonwebtoken::decode::<Value>(&id_token, &DecodingKey::from_jwk(&jwk).unwrap(), &v).expect("signed by Learn").claims;
    let lti = |k: &str| claims[format!("https://purl.imsglobal.org/spec/lti/claim/{k}")].clone();
    assert_eq!(
        (claims["sub"].clone(), claims["nonce"].clone(), lti("message_type"), lti("version")),
        (json!(asha.user.to_string()), json!("n-1"), json!("LtiResourceLinkRequest"), json!("1.3.0"))
    );
    assert_eq!(
        (lti("resource_link")["id"].clone(), lti("context")["id"].clone(), lti("deployment_id")),
        (json!(lesson.to_string()), json!(course.to_string()), tool["deployment_id"].clone())
    );
    assert_eq!(lti("roles"), json!(["http://purl.imsglobal.org/vocab/lis/v2/membership#Learner"]));
    assert_eq!(lti("custom"), json!({"level": "beginner"}));
    assert_eq!(claims.get("email"), None, "no name or email unless the tool may know them");
    let lineitem = claims["https://purl.imsglobal.org/spec/lti-ags/claim/endpoint"]["lineitem"].as_str().unwrap().to_string();
    assert_eq!(lineitem, format!("https://academy.example/api/app/lms/lti/ags/{lesson}"));

    // ───────────── grades back: a client assertion for a token, then the score ─────────────
    let now = chrono::Utc::now().timestamp();
    let token_url = "https://academy.example/api/site/scorm/lms/lti/token";
    let assertion = |jti: &str, key: &rsa::RsaPrivateKey| {
        let c = json!({"iss": client, "sub": client, "aud": token_url, "iat": now, "exp": now + 60, "jti": jti});
        jsonwebtoken::encode(&Header::new(Algorithm::RS256), &c, &EncodingKey::from_rsa_der(key.to_pkcs1_der().unwrap().as_bytes())).unwrap()
    };
    let ask = |a: String| {
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "client_credentials")
            .append_pair("client_assertion_type", "urn:ietf:params:oauth:client-assertion-type:jwt-bearer")
            .append_pair("client_assertion", &a)
            .append_pair("scope", "https://purl.imsglobal.org/spec/lti-ags/scope/score")
            .finish();
        let req = SiteRequest {
            tenant: t.tenant,
            user: None,
            method: "POST".into(),
            path: "/lti/token".into(),
            query: Map::new(),
            headers: Map::new(),
            body: form.into_bytes(),
            client_ip: "203.0.113.9".into(),
        };
        let (site, k) = (t.site.clone(), t.k.clone());
        async move { site.handle(&k, req).await.expect("token endpoint") }
    };
    let first = assertion("j-1", &tool_key);
    let r = ask(first.clone()).await;
    let answer: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(
        (r.status, answer["token_type"].clone(), answer["scope"].clone()),
        (200, json!("Bearer"), json!("https://purl.imsglobal.org/spec/lti-ags/scope/score"))
    );
    assert_eq!(ask(first).await.status, 400, "an assertion is used once");
    let stranger = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
    assert_eq!(ask(assertion("j-2", &stranger)).await.status, 400, "signed by another key");
    // The server turns the bearer token into the tool's service user, as here.
    let (session, _) = t.k.verify_api_key(answer["access_token"].as_str().unwrap()).await.expect("an API key");
    let tool_ctx = t.k.load_ctx(t.tenant, session.user, None, "lti".into()).await.unwrap();
    let item = t.send(&tool_ctx, "GET", &format!("lti/ags/{lesson}"), b"", &[]).await.expect("the line item");
    assert_eq!(serde_json::from_slice::<Value>(&item.body).unwrap()["id"], json!(lineitem));
    let score = |user: Uuid, progress: &str| {
        serde_json::to_vec(&json!({"userId": user.to_string(), "scoreGiven": 45, "scoreMaximum": 50, "activityProgress": progress,
                                   "gradingProgress": "FullyGraded", "timestamp": "2026-11-04T10:00:00Z"}))
        .unwrap()
    };
    assert!(
        matches!(err(t.send(asha, "POST", &format!("lti/ags/{lesson}/scores"), &score(asha.user, "Completed"), &[]).await), Error::Forbidden(_)),
        "the tool's line item only"
    );
    assert!(t.send(&tool_ctx, "POST", &format!("lti/ags/{lesson}/scores"), &score(ben.user, "Completed"), &[]).await.is_err(), "not a learner of the lesson");
    let midway = t.send(&tool_ctx, "POST", &format!("lti/ags/{lesson}/scores"), &score(asha.user, "InProgress"), &[]).await.expect("a score");
    assert_eq!(serde_json::from_slice::<Value>(&midway.body).unwrap()["completed"], json!(false));
    let done = t.send(&tool_ctx, "POST", &format!("lti/ags/{lesson}/scores"), &score(asha.user, "Completed"), &[]).await.expect("the grade");
    let done: Value = serde_json::from_slice(&done.body).unwrap();
    assert_eq!((done["completed"].clone(), dec(&done["score_percent"])), (json!(true), n("90")));
    let via = t.list(&t.admin, "LmsLessonProgress", json!({"lesson": lesson.to_string()})).await.unwrap();
    assert_eq!(via[0]["completed_via"], json!("LTI"));
    assert_eq!(dec(&t.get("LmsEnrollment", enrolment).await["progress_percent"]), n("80"), "four of five lessons");
    assert!(
        err(t.try_act(asha, "LmsEnrollment", enrolment, "complete_lesson", json!({"lesson": lesson.to_string()})).await).to_string().contains("quiz lessons"),
        "a grading tool's lesson is not marked done by hand"
    );

    // A tool that sends no grades: its lessons are the learner's to mark done.
    let plain = uid(&t
        .insert(manager, "LmsLtiTool", json!({"tool_name": "Reader", "login_url": "https://reader.test/login", "launch_url": "https://reader.test/launch"}))
        .await);
    let read = uid(&t
        .insert(teacher, "LmsLesson", json!({"title": "Read", "chapter": chapter.to_string(), "lesson_type": "LTI", "lti_tool": plain.to_string()}))
        .await);
    assert!(
        matches!(err(t.send(&tool_ctx, "POST", &format!("lti/ags/{read}/scores"), &score(asha.user, "Completed"), &[]).await), Error::NotFound(_)),
        "a tool grades its own lessons only"
    );
    let marked = t.act(asha, "LmsEnrollment", enrolment, "complete_lesson", json!({"lesson": read.to_string()})).await;
    assert_eq!(dec(&marked["progress_percent"]), n("83.33"), "five of six");
}

/// LiveKit's room service as a stand-in: `ListParticipants` answers with `here`, `DeleteRoom` with `{}`.
async fn room_service(here: Arc<Mutex<Vec<Value>>>) -> String {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else { return };
            let here = here.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(sock);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let path = line.split(' ').nth(1).unwrap_or_default().to_string();
                let mut length = 0usize;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).await.unwrap();
                    let h = h.trim_end();
                    if h.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = h.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; length];
                reader.read_exact(&mut body).await.unwrap();
                let answer = match path.as_str() {
                    "/twirp/livekit.RoomService/ListParticipants" => json!({"participants": here.lock().unwrap().clone()}),
                    _ => json!({}),
                };
                let text = answer.to_string();
                let mut sock = reader.into_inner();
                let head = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", text.len());
                sock.write_all(head.as_bytes()).await.unwrap();
                sock.write_all(text.as_bytes()).await.unwrap();
            });
        }
    });
    url
}

#[test]
fn live_sessions_end_to_end() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(live_sessions()).await.unwrap() });
}

/// A cohort's live session without a link gets a meeting (moved with the session), members get their
/// join link on the lesson page and in the reminder, attendance is read from the meeting once it is
/// over and credits the Live lesson by the session's rule, and an instructor can mark it by hand. A
/// session with a link of its own, or a workspace without Comms, keeps the typed link and manual marks.
async fn live_sessions() {
    use chrono::{Duration, Utc};
    use ferrum_app_comms::meetings;
    let url = std::env::var("FERRUM_LMS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_lms_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 16, ..Default::default() }).await.expect("connect");
    reset(&db).await;
    ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    packages.extend(ferrum_app_lms::packages().expect("app packages").into_iter().filter(|p| !CONNECTORS.contains(&p.name())));
    packages.extend(ferrum_app_comms::packages().expect("Comms' packages"));
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    let lms_packages: Vec<String> = ferrum_app_lms::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("lms", &lms_packages, ferrum_app_lms::register);
    hooks.own("lms", &lms_packages);
    let mut comms = None;
    hooks.app("comms", &[], |h| {
        ferrum_app_comms::register(h);
        comms = Some(h.vault());
    });
    let comms_packages: Vec<String> = ferrum_app_comms::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.own("comms", &comms_packages);
    let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
    ferrum_domain::maintenance(&k).await.expect("domain maintenance");
    // LiveKit's key and secret as the operator gives them to Comms' vault, bound to the meeting server's hosts.
    let comms = comms.expect("Comms' handle");
    for (name, value) in [("meet.key", "APIlive"), ("meet.secret", "live-secret")] {
        use ferrum_kernel::vault::{New, Rule, Scope, Zeroizing};
        let rule = Rule { reveal: name == "meet.key", hosts: vec!["meet.live.test".into(), "127.0.0.1".into()], ..Default::default() };
        comms.set(&k, Scope::Installation, name, New::Value(Zeroizing::new(value.as_bytes().to_vec())), rule).await.expect("set");
    }
    let here: Arc<Mutex<Vec<Value>>> = Arc::default();
    let api = room_service(here.clone()).await;
    // SAFETY: the tests of this file run one at a time (`DB`).
    let meeting_server = |on: bool| unsafe {
        for (var, value) in [("FERRUM_MEET_URL", "wss://meet.live.test"), ("FERRUM_MEET_API_URL", api.as_str())] {
            if on {
                std::env::set_var(var, value);
            } else {
                std::env::remove_var(var);
            }
        }
    };
    meeting_server(true);
    let setup = |slug: &'static str, packages: &'static [&'static str]| {
        let k = k.clone();
        async move {
            let tenant = k
                .create_tenant(NewTenant {
                    slug: slug.into(),
                    name: slug.into(),
                    admin_email: format!("admin@{slug}.test"),
                    admin_password: PW.into(),
                    admin_name: None,
                    packages: packages.iter().map(|p| p.to_string()).collect(),
                    settings: Some(json!({"timezone": "Europe/Berlin"})),
                })
                .await
                .expect("tenant");
            let session = k.login(slug, &format!("admin@{slug}.test"), PW).await.expect("login");
            let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
            T { k: k.clone(), tenant, admin, site: k.hooks.site("lms").cloned().expect("site") }
        }
    };
    let t = setup("live", &["lms", "comms"]).await;
    let (teacher, stranger) = (t.user("teacher@live.test", "Tara Teacher", "Instructor").await, t.user("other@live.test", "Omar Other", "Instructor").await);
    let (asha, ben, cy) = (
        t.user("asha@live.test", "Asha Rao", "Learner").await,
        t.user("ben@live.test", "Ben Okafor", "Learner").await,
        t.user("cy@live.test", "Cy Cole", "Learner").await,
    );
    t.insert(&t.admin, "CommsSettings", json!({"public_url": "https://live.test"})).await;
    let course = uid(&t
        .insert(&teacher, "LmsCourse", json!({"title": "Live Basics", "visibility": "Public", "instructors": [{"instructor": "teacher@live.test"}]}))
        .await);
    let (_, lessons) = t.chapter(&teacher, course, "Week one", &[json!({"title": "Q&A", "lesson_type": "Live"}), json!({"title": "Reading"})]).await;
    let (live_lesson, reading) = (lessons[0], lessons[1]);
    t.update(&teacher, "LmsCourse", course, json!({"status": "Published"})).await;
    let today = teacher.today();
    let cohort = uid(&t
        .insert(
            &teacher,
            "LmsCohort",
            json!({"course": course, "title": "Spring", "start_date": today.to_string(), "end_date": (today + Duration::days(60)).to_string(),
                   "instructors": [{"instructor": "teacher@live.test"}]}),
        )
        .await);
    let mut enrolments = vec![];
    for who in [&asha, &ben, &cy] {
        enrolments.push(uid(&t.insert(who, "LmsEnrollment", json!({"course": course, "cohort": cohort.to_string()})).await));
    }
    // A lesson that is not Live cannot be credited by a session.
    let soon = Utc::now() + Duration::minutes(30);
    let wrong =
        t.try_update(&teacher, "LmsCohort", cohort, json!({"sessions": [{"title": "X", "starts_at": soon.to_rfc3339(), "lesson": reading.to_string()}]})).await;
    assert!(field_error(wrong, "lesson").contains("Live"));
    t.update(
        &teacher,
        "LmsCohort",
        cohort,
        json!({"sessions": [
            {"title": "Q&A", "starts_at": soon.to_rfc3339(), "duration_minutes": 60, "lesson": live_lesson.to_string()},
            {"title": "Office hours", "starts_at": (soon + Duration::days(1)).to_rfc3339(), "duration_minutes": 30, "join_url": "https://meet.live.test/office"},
        ]}),
    )
    .await;
    let sessions = t.get("LmsCohort", cohort).await["sessions"].as_array().unwrap().clone();
    let (qa, office) = (vid(&sessions[0]["id"]), vid(&sessions[1]["id"]));
    let made = meetings::find(&t.k, t.tenant, "LmsCohortSession", qa).await.unwrap().expect("a meeting for the session");
    assert_eq!((made.starts_at.timestamp(), (made.ends_at - made.starts_at).num_minutes()), (soon.timestamp(), 60));
    assert!(meetings::find(&t.k, t.tenant, "LmsCohortSession", office).await.unwrap().is_none(), "a session with a link of its own keeps it");
    // Members get their own link on the lesson page, the dashboard and in the reminder.
    let room = format!("https://live.test/meet/room/{}", made.id);
    let page = t.page(Some(&asha), &format!("/lessons/{live_lesson}")).await;
    assert_eq!(
        (page["live"][0]["join_url"].clone(), page["live"][0]["has_meeting"].clone(), page["live"][0]["attended"].clone()),
        (json!(room), json!(true), Value::Null)
    );
    let on_dash = t.page(Some(&asha), "/dashboard").await["upcoming_sessions"].clone();
    let by_title = |title: &str| on_dash.as_array().unwrap().iter().find(|s| s["title"] == json!(title)).cloned().unwrap();
    assert_eq!((by_title("Q&A")["join_url"].clone(), by_title("Office hours")["join_url"].clone()), (json!(room), json!("https://meet.live.test/office")));
    ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("maintenance");
    let told: i64 =
        t.count("select count(*) from notification where tenant_id = $1 and user_id = $2 and body like $3", asha.user, &format!("%Join: {room}%")).await;
    assert_eq!(told, 1, "the reminder carries the meeting's link");
    // Moved with the session.
    let later = soon + Duration::minutes(15);
    let mut moved = t.get("LmsCohort", cohort).await["sessions"].as_array().unwrap().clone();
    moved[0]["starts_at"] = json!(later.to_rfc3339());
    moved[0]["duration_minutes"] = json!(45);
    t.update(&teacher, "LmsCohort", cohort, json!({"sessions": moved})).await;
    let after = meetings::get(&t.k, t.tenant, made.id).await.unwrap();
    assert_eq!((after.starts_at.timestamp(), (after.ends_at - after.starts_at).num_minutes()), (later.timestamp(), 45));
    // Nothing is read before it is over.
    assert_eq!(t.count("select count(*) from lms_session_attendance where tenant_id = $1 and $2::uuid is not null and $3 = $3", Uuid::nil(), "").await, 0);

    // It is over: Asha was there the whole time, Ben for ten minutes, Cy not at all.
    let began = Utc::now() - Duration::minutes(80);
    t.sql(
        &format!(
            "update e_lms_cohort__sessions set starts_at = '{}', duration_minutes = 60 where tenant_id = $1 and id = '{qa}' and $2::uuid is not null",
            began.to_rfc3339()
        ),
        Uuid::nil(),
    )
    .await;
    t.sql(
        &format!(
            "update comms_meeting set starts_at = '{}', ends_at = '{}' where tenant_id = $1 and id = '{}' and $2::uuid is not null",
            began.to_rfc3339(),
            (began + Duration::minutes(60)).to_rfc3339(),
            made.id
        ),
        Uuid::nil(),
    )
    .await;
    let now = Utc::now().timestamp();
    let identity = |who: &Ctx, n: &str| format!("{}.{n}", who.user.simple());
    *here.lock().unwrap() = vec![
        json!({"identity": identity(&asha, "a1b2c3d4"), "name": "Asha Rao", "joined_at": (now - 3500).to_string()}),
        json!({"identity": identity(&ben, "e5f6a7b8"), "name": "Ben Okafor", "joined_at": (now - 600).to_string()}),
        json!({"identity": "guest.6578616d706c65.11223344", "name": "Outsider (guest)", "joined_at": now - 3000}),
    ];
    ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("maintenance");
    let report = t.act(&teacher, "LmsCohort", cohort, "session_attendance", json!({"session": qa.to_string()})).await;
    let rows: Vec<(String, bool, i64, String)> = report["learners"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["learner"].as_str().unwrap().to_string(),
                r["attended"].as_bool().unwrap(),
                r["minutes"].as_i64().unwrap(),
                r["source"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(rows.len(), 3, "every learner of the cohort, and nobody else: {rows:?}");
    let row = |who: &str| rows.iter().find(|r| r.0 == who).unwrap().clone();
    let (a, b, c) = (row("asha@live.test"), row("ben@live.test"), row("cy@live.test"));
    assert!(a.1 && (57..=59).contains(&a.2) && a.3 == "Meeting", "{a:?}");
    assert!(!b.1 && (9..=11).contains(&b.2), "ten of sixty minutes is under half: {b:?}");
    assert!(!c.1 && c.2 == 0, "{c:?}");
    let credited = |enrolment: Uuid| {
        let t = &t;
        async move {
            t.count("select count(*) from e_lms_lesson_progress where tenant_id = $1 and enrollment = $2 and completed_via = $3", enrolment, "Live Session")
                .await
        }
    };
    assert_eq!((credited(enrolments[0]).await, credited(enrolments[1]).await, credited(enrolments[2]).await), (1, 0, 0), "attending credits the lesson");
    assert!(meetings::get(&t.k, t.tenant, made.id).await.unwrap().ended_at.is_some(), "the meeting was closed");
    let page = t.page(Some(&asha), &format!("/lessons/{live_lesson}")).await;
    assert_eq!((page["completed"].clone(), page["live"][0]["attended"].clone()), (json!(true), json!(true)));
    ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("maintenance");
    assert_eq!(credited(enrolments[0]).await, 1, "read once");

    // An instructor marks Ben present by hand: it credits the lesson, and only instructors of the course may.
    assert!(matches!(
        err(t.try_act(&stranger, "LmsCohort", cohort, "mark_attendance", json!({"session": qa.to_string(), "learner": "ben@live.test"})).await),
        Error::Forbidden(_)
    ));
    assert!(matches!(
        err(t.try_act(&ben, "LmsCohort", cohort, "mark_attendance", json!({"session": qa.to_string(), "learner": "ben@live.test"})).await),
        Error::Forbidden(_) | Error::NotFound(_)
    ));
    assert!(
        field_error(
            t.try_act(&teacher, "LmsCohort", cohort, "mark_attendance", json!({"session": qa.to_string(), "learner": "nobody@live.test"})).await,
            "learner"
        )
        .contains("not a learner")
    );
    assert!(
        field_error(
            t.try_act(&teacher, "LmsCohort", cohort, "mark_attendance", json!({"session": Uuid::new_v4().to_string(), "learner": "ben@live.test"})).await,
            "session"
        )
        .contains("not a live session")
    );
    let marked = t.act(&teacher, "LmsCohort", cohort, "mark_attendance", json!({"session": qa.to_string(), "learner": "ben@live.test", "minutes": 50})).await;
    assert_eq!((marked["attended"].clone(), marked["minutes"].clone(), marked["source"].clone()), (json!(true), json!(50), json!("Instructor")));
    assert_eq!(credited(enrolments[1]).await, 0, "the lesson says who credited it");
    assert_eq!(
        t.count("select count(*) from e_lms_lesson_progress where tenant_id = $1 and enrollment = $2 and completed_via = $3", enrolments[1], "Instructor")
            .await,
        1
    );

    // A session may be taken away: its meeting ends.
    let (extra,) = {
        let mut all = t.get("LmsCohort", cohort).await["sessions"].as_array().unwrap().clone();
        all.push(json!({"title": "Spare", "starts_at": (Utc::now() + Duration::days(3)).to_rfc3339()}));
        t.update(&teacher, "LmsCohort", cohort, json!({"sessions": all})).await;
        let spare = vid(&t.get("LmsCohort", cohort).await["sessions"].as_array().unwrap().iter().find(|s| s["title"] == json!("Spare")).unwrap()["id"]);
        (spare,)
    };
    assert!(meetings::find(&t.k, t.tenant, "LmsCohortSession", extra).await.unwrap().is_some_and(|m| m.ended_at.is_none()));
    let mut kept = t.get("LmsCohort", cohort).await["sessions"].as_array().unwrap().clone();
    kept.retain(|s| s["title"] != json!("Spare"));
    t.update(&teacher, "LmsCohort", cohort, json!({"sessions": kept})).await;
    assert!(meetings::find(&t.k, t.tenant, "LmsCohortSession", extra).await.unwrap().is_some_and(|m| m.ended_at.is_some()));

    // Without a meeting server: the typed link and the instructor's marks, as before.
    meeting_server(false);
    let mut plain = t.get("LmsCohort", cohort).await["sessions"].as_array().unwrap().clone();
    plain.push(json!({"title": "No server", "starts_at": (Utc::now() + Duration::days(4)).to_rfc3339(), "join_url": "https://typed.test/class"}));
    plain.push(json!({"title": "No link", "starts_at": (Utc::now() + Duration::days(5)).to_rfc3339(), "lesson": live_lesson.to_string()}));
    t.update(&teacher, "LmsCohort", cohort, json!({"sessions": plain})).await;
    let bare = t.get("LmsCohort", cohort).await["sessions"].as_array().unwrap().iter().find(|s| s["title"] == json!("No link")).unwrap().clone();
    assert!(meetings::find(&t.k, t.tenant, "LmsCohortSession", vid(&bare["id"])).await.unwrap().is_none());
    ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("maintenance");
    t.act(&teacher, "LmsCohort", cohort, "mark_attendance", json!({"session": bare["id"], "learner": "cy@live.test"})).await;
    assert_eq!(
        t.count("select count(*) from e_lms_lesson_progress where tenant_id = $1 and enrollment = $2 and completed_via = $3", enrolments[2], "Instructor")
            .await,
        1
    );

    // A workspace without Comms at all.
    let plain_t = setup("plainco", &["lms"]).await;
    meeting_server(true);
    let tutor = plain_t.user("tutor@plainco.test", "Tess Tutor", "Instructor").await;
    let pupil = plain_t.user("pupil@plainco.test", "Pat Pupil", "Learner").await;
    let course = uid(&plain_t
        .insert(&tutor, "LmsCourse", json!({"title": "Plain", "visibility": "Public", "instructors": [{"instructor": "tutor@plainco.test"}]}))
        .await);
    let (_, lessons) = plain_t.chapter(&tutor, course, "One", &[json!({"title": "Class", "lesson_type": "Live"})]).await;
    plain_t.update(&tutor, "LmsCourse", course, json!({"status": "Published"})).await;
    let cohort = uid(&plain_t
        .insert(
            &tutor,
            "LmsCohort",
            json!({"course": course, "title": "Only", "start_date": today.to_string(), "end_date": (today + Duration::days(9)).to_string(),
                   "instructors": [{"instructor": "tutor@plainco.test"}],
                   "sessions": [{"title": "Class", "starts_at": (Utc::now() + Duration::days(1)).to_rfc3339(), "join_url": "https://typed.test/plain", "lesson": lessons[0].to_string()}]}),
        )
        .await);
    let enrolment = uid(&plain_t.insert(&pupil, "LmsEnrollment", json!({"course": course, "cohort": cohort.to_string()})).await);
    let class = vid(&plain_t.get("LmsCohort", cohort).await["sessions"][0]["id"]);
    assert!(meetings::find(&plain_t.k, plain_t.tenant, "LmsCohortSession", class).await.unwrap().is_none());
    assert_eq!(plain_t.page(Some(&pupil), &format!("/lessons/{}", lessons[0])).await["live"][0]["join_url"], json!("https://typed.test/plain"));
    plain_t.act(&tutor, "LmsCohort", cohort, "mark_attendance", json!({"session": class.to_string(), "learner": "pupil@plainco.test"})).await;
    assert_eq!(
        plain_t
            .count("select count(*) from e_lms_lesson_progress where tenant_id = $1 and enrollment = $2 and completed_via = $3", enrolment, "Instructor")
            .await,
        1
    );
    meeting_server(false);
}

// ───────────────────────────── compliance: due dates, expiry, rules, programmes, teams ─────────────────────────────

/// A fresh workspace of Europe/Berlin with Learn and `extra` packages installed (`installs` names the
/// ones the workspace gets), the hooks of `register` beside Learn's.
async fn boot(slug: &str, extra: Vec<ferrum_meta::Package>, installs: &[&str], register: fn(&mut HookRegistry)) -> T {
    boot_with(slug, extra, installs, register, None).await
}

/// Mail the server would send, kept in the outbox (sign-up and sign-in codes are read from there).
struct NoMail;

#[async_trait::async_trait]
impl ferrum_kernel::Mailer for NoMail {
    async fn send(&self, _to: &str, _subject: &str, _html: &str) -> ferrum_kernel::Result<()> {
        Ok(())
    }
}

/// The latest six-digit code mailed to `to`.
async fn mailed_code(t: &T, to: &str) -> String {
    let mut tx = t.k.db.system_tx().await.unwrap();
    let html: String = sqlx::query_scalar(
        "select payload->>'html' from outbox where tenant_id = $1 and topic = 'ferrum.mail' and payload->>'to' = $2 order by id desc limit 1",
    )
    .bind(t.tenant)
    .bind(to)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    html.split(|c: char| !c.is_ascii_digit()).find(|w| w.len() == 6).unwrap().to_string()
}

/// Every event waiting in the outbox handed to its sinks.
async fn drain(k: &Kernel) {
    while k.dispatch_outbox_once().await.expect("outbox") > 0 {}
}

async fn boot_with(
    slug: &str,
    extra: Vec<ferrum_meta::Package>,
    installs: &[&str],
    register: fn(&mut HookRegistry),
    mailer: Option<Arc<dyn ferrum_kernel::Mailer>>,
) -> T {
    boot_full(slug, extra, installs, register, mailer, KernelSettings::default()).await
}

/// [`boot_with`] with the kernel's settings given (Payments' pages need the server's public address).
async fn boot_full(
    slug: &str,
    extra: Vec<ferrum_meta::Package>,
    installs: &[&str],
    register: fn(&mut HookRegistry),
    mailer: Option<Arc<dyn ferrum_kernel::Mailer>>,
    settings: KernelSettings,
) -> T {
    static REPORTS: std::sync::Once = std::sync::Once::new();
    let url = std::env::var("FERRUM_LMS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_lms_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 16, ..Default::default() }).await.expect("connect");
    reset(&db).await;
    ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_lms::packages().expect("app packages").into_iter().filter(|p| !CONNECTORS.contains(&p.name())));
    packages.extend(extra);
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    let lms_packages: Vec<String> = ferrum_app_lms::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("lms", &lms_packages, ferrum_app_lms::register);
    hooks.own("lms", &lms_packages);
    register(&mut hooks);
    REPORTS.call_once(|| {
        for source in ferrum_app_lms::reports() {
            ferrum_domain::reports::add_source(source);
        }
    });
    let k = Kernel::boot(db, catalog, hooks, settings, mailer).await.expect("boot");
    ferrum_domain::maintenance(&k).await.expect("domain maintenance");
    let mut packages = vec!["lms".to_string()];
    packages.extend(installs.iter().map(|p| p.to_string()));
    let tenant = k
        .create_tenant(NewTenant {
            slug: slug.into(),
            name: "Acme Works".into(),
            admin_email: format!("admin@{slug}.test"),
            admin_password: PW.into(),
            admin_name: None,
            packages,
            settings: Some(json!({"fiscal_year_start_month": 4, "timezone": "Europe/Berlin"})),
        })
        .await
        .expect("tenant");
    let session = k.login(slug, &format!("admin@{slug}.test"), PW).await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let site = k.hooks.site("lms").cloned().expect("site registered");
    T { k: k.clone(), tenant, admin, site }
}

/// Noon of `date` in the workspace's zone: an instant on which Learn's upkeep reads that date.
fn noon(date: chrono::NaiveDate) -> chrono::DateTime<chrono::Utc> {
    use chrono::TimeZone;
    chrono_tz::Europe::Berlin.from_local_datetime(&date.and_hms_opt(12, 0, 0).unwrap()).unwrap().with_timezone(&chrono::Utc)
}

fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(f).await.unwrap() });
}

/// A published course of `lessons` article lessons with the given extra course fields.
async fn course_of(t: &T, who: &Ctx, title: &str, lessons: usize, extra: Value) -> (Uuid, Vec<Uuid>) {
    let mut c = json!({"title": title, "instructors": [{"instructor": who.email}]});
    c.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
    let course = uid(&t.insert(who, "LmsCourse", c).await);
    let list: Vec<Value> = (0..lessons).map(|i| json!({"title": format!("Lesson {}", i + 1)})).collect();
    let (_, ids) = t.chapter(who, course, "Main", &list).await;
    t.update(who, "LmsCourse", course, json!({"status": "Published"})).await;
    (course, ids)
}

/// Enrols `emails` by an instructor's bulk action; their enrolments by email.
async fn enrol(t: &T, who: &Ctx, course: Uuid, emails: &[&str]) -> HashMap<String, Uuid> {
    t.act(who, "LmsCourse", course, "enroll_learners", json!({"learners": emails.join(",")})).await;
    let rows = t.list(&t.admin, "LmsEnrollment", json!({"course": course.to_string()})).await.unwrap();
    rows.iter().map(|r| (r["learner"].as_str().unwrap().to_string(), uid(r))).collect()
}

/// Every lesson of the course done by the learner's enrolment.
async fn finish(t: &T, who: &Ctx, enrolment: Uuid, lessons: &[Uuid]) {
    for l in lessons {
        t.act(who, "LmsEnrollment", enrolment, "complete_lesson", json!({"lesson": l.to_string()})).await;
    }
}

fn states(report: &Value) -> BTreeMap<String, String> {
    report["rows"].as_array().unwrap().iter().map(|r| (r["learner"].as_str().unwrap().to_string(), r["state"].as_str().unwrap().to_string())).collect()
}

#[test]
fn due_dates_and_reminders() {
    run(due_dates());
}

/// An enrolment is due N days after it is made (a learner cannot choose their own date; an instructor
/// can), the report names its state on a day, and the upkeep reminds before the due date and after it
/// exactly once each, never after completion, again when the date moves, as the course or the settings say.
async fn due_dates() {
    use chrono::Duration;
    let t = boot("due", vec![], &[], |_| {}).await;
    let manager = t.user("manager@due.test", "Mona Manager", "LMS Manager").await;
    let [asha, ben, chen, dee] =
        [("asha", "Asha Rao"), ("ben", "Ben Okafor"), ("chen", "Chen Wei"), ("dee", "Dee Dunn")].map(|(a, n)| (format!("{a}@due.test"), n));
    let (mut people, mut who) = (vec![], HashMap::new());
    for (email, name) in [&asha, &ben, &chen, &dee] {
        let ctx = t.user(email, name, "Learner").await;
        who.insert(email.clone(), ctx.clone());
        people.push(ctx);
    }
    let today = manager.today();
    let day = |n: i64| (today + Duration::days(n)).to_string();
    let (course, lessons) = course_of(&t, &manager, "Fire Safety", 2, json!({"due_days": 10})).await;

    // Asha tries to give herself a far date: the course's days decide. The manager sets Chen's by hand.
    let mine = t.insert(&who[&asha.0], "LmsEnrollment", json!({"course": course.to_string(), "due_date": "2099-01-01"})).await;
    assert_eq!(mine["due_date"], json!(day(10)));
    let by_hand = t.insert(&manager, "LmsEnrollment", json!({"course": course.to_string(), "learner": chen.0, "due_date": day(5)})).await;
    assert_eq!(by_hand["due_date"], json!(day(5)));
    let all = enrol(&t, &manager, course, &[&ben.0, &dee.0]).await;
    assert_eq!(t.get("LmsEnrollment", all[&ben.0]).await["due_date"], json!(day(10)), "worked out from the course when made by an instructor");
    let (asha_e, chen_e) = (uid(&mine), uid(&by_hand));
    let _ = err(t.try_update(&who[&asha.0], "LmsEnrollment", asha_e, json!({"due_date": "2099-01-01"})).await);

    // States on the day: nobody has started.
    assert!(states(&t.report(&manager, "lms_training_status", &[("as_of", day(0))]).await).values().all(|s| s == "Not Started"));
    t.act(&who[&ben.0], "LmsEnrollment", all[&ben.0], "complete_lesson", json!({"lesson": lessons[0].to_string()})).await;
    finish(&t, &who[&dee.0], all[&dee.0], &lessons).await;
    let r = t.report(&manager, "lms_training_status", &[("as_of", day(6))]).await;
    let s = states(&r);
    assert_eq!(s[&ben.0], "In Progress");
    assert_eq!(s[&dee.0], "Completed");
    assert_eq!(s[&chen.0], "Overdue", "past its date on the 6th day");
    assert_eq!(s[&asha.0], "Not Started");
    assert_eq!(r["totals"]["overdue"], json!(1));
    assert_eq!(r["totals"]["completion_rate"].as_str().map(|v| v.parse::<f64>().unwrap()), Some(25.0));
    let only = t.report(&manager, "lms_training_status", &[("as_of", day(6)), ("state", "Overdue".into())]).await;
    assert_eq!(only["rows"].as_array().unwrap().len(), 1);
    assert_eq!(only["rows"][0]["days_overdue"], json!(1));

    // Nothing yet today; the 7th day opens the three-day window of the two enrolments due on the 10th, and
    // Chen's, due on the 5th, is a day overdue and past it.
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, noon(today + Duration::days(2))).await.unwrap();
    assert_eq!(
        t.notes(&who[&chen.0], "Due soon").await + t.notes(&who[&asha.0], "Due soon").await,
        1,
        "Chen's window (the 2nd to the 5th) is open, Asha's is not"
    );
    let at = noon(today + Duration::days(7));
    finish(&t, &who[&asha.0], asha_e, &lessons).await;
    for _ in 0..2 {
        ferrum_app_lms::maintenance_at(&t.k, t.tenant, at).await.unwrap();
    }
    assert_eq!(t.notes(&who[&ben.0], "Due soon").await, 1, "once, however often the upkeep runs");
    assert_eq!(t.notes(&who[&asha.0], "Due soon").await, 0, "a completed enrolment is left alone");
    assert_eq!(t.notes(&who[&chen.0], "Overdue").await, 1);
    assert_eq!(t.notes(&who[&dee.0], "Due soon").await + t.notes(&who[&dee.0], "Overdue").await, 0);
    // A new date earns the reminders again.
    t.update(&manager, "LmsEnrollment", chen_e, json!({"due_date": day(9)})).await;
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, at).await.unwrap();
    assert_eq!(t.notes(&who[&chen.0], "Due soon").await, 2, "the 9th is two days off: its window is open");
    // The 11th: the two enrolments due on the 10th are overdue.
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, noon(today + Duration::days(11))).await.unwrap();
    assert_eq!(t.notes(&who[&ben.0], "Overdue").await, 1);
    assert_eq!(t.notes(&who[&chen.0], "Overdue").await, 2);
    assert_eq!(t.notes(&who[&asha.0], "Overdue").await, 0);

    // The course's own offsets win over Learn Settings, and 0 is off.
    let (quiet, _) = course_of(&t, &manager, "Quiet", 1, json!({"due_days": 4, "due_reminder_days": 0, "overdue_reminder_days": 0})).await;
    enrol(&t, &manager, quiet, &[&ben.0]).await;
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, noon(today + Duration::days(40))).await.unwrap();
    assert_eq!(t.notes(&who[&ben.0], "Due soon: Quiet").await + t.notes(&who[&ben.0], "Overdue: Quiet").await, 0);
}

#[test]
fn certificates_expire_and_are_recertified() {
    run(expiry());
}

/// A certificate valid for 30 days: valid with its date on the public page; its holder is enrolled
/// again five days before it expires, once, due on the day; completing that early replaces it (the old
/// one stays verifiable, as superseded); one nobody renewed reads expired, also on the public page,
/// before the upkeep has marked it; renewing it late replaces it just the same; a course that does not
/// re-enrol only lets it expire.
async fn expiry() {
    use chrono::Duration;
    let t = boot("expiry", vec![], &[], |_| {}).await;
    let manager = t.user("manager@expiry.test", "Mona Manager", "LMS Manager").await;
    let mut who = HashMap::new();
    for name in ["asha", "ben", "chen", "dee"] {
        who.insert(name, t.user(&format!("{name}@expiry.test"), name, "Learner").await);
    }
    let email = |n: &str| format!("{n}@expiry.test");
    let today = manager.today();
    let day = |n: i64| (today + Duration::days(n)).to_string();
    let (course, lessons) =
        course_of(&t, &manager, "Safety Refresher", 2, json!({"issue_certificate": true, "certificate_valid_days": 30, "recertify_before_days": 5})).await;
    let first = enrol(&t, &manager, course, &[&email("asha"), &email("ben"), &email("chen")]).await;
    for n in ["asha", "ben", "chen"] {
        finish(&t, &who[n], first[&email(n)], &lessons).await;
    }
    let cert_of = |e: Uuid| {
        let t = &t;
        async move { t.get("LmsCertificate", vid(&t.get("LmsEnrollment", e).await["certificate"])).await }
    };
    let asha_cert = cert_of(first[&email("asha")]).await;
    assert_eq!(asha_cert["expires_on"], json!(day(30)));
    let code = asha_cert["verification_code"].as_str().unwrap().to_string();
    let seen = |code: String| {
        let t = &t;
        async move { t.page(None, &format!("/certificates/{code}")).await["certificate"].clone() }
    };
    let v = seen(code.clone()).await;
    assert_eq!((v["valid"].clone(), v["status"].clone(), v["expires_on"].clone()), (json!(true), json!("Valid"), json!(day(30))));

    // Valid and not near its end: nothing happens on the 10th.
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, noon(today + Duration::days(10))).await.unwrap();
    assert_eq!(t.list(&t.admin, "LmsEnrollment", json!({"course": course.to_string()})).await.unwrap().len(), 3);

    // Expiring: five days before the 30th the three holders are enrolled again, once however often it runs.
    for _ in 0..2 {
        ferrum_app_lms::maintenance_at(&t.k, t.tenant, noon(today + Duration::days(26))).await.unwrap();
    }
    let all = t.list(&t.admin, "LmsEnrollment", json!({"course": course.to_string()})).await.unwrap();
    assert_eq!(all.len(), 6, "one new enrolment each");
    let again = |n: &str| {
        all.iter().find(|r| r["learner"] == json!(email(n)) && r["cycle"] == json!(2)).cloned().unwrap_or_else(|| panic!("no recertification for {n}"))
    };
    let a2 = again("asha");
    assert_eq!(
        (a2["status"].clone(), a2["due_date"].clone(), a2["previous"].clone()),
        (json!("Active"), json!(day(30)), json!(first[&email("asha")].to_string()))
    );
    assert_eq!(t.get("LmsEnrollment", first[&email("asha")]).await["status"], json!("Completed"), "the history of the old enrolment stays");
    assert_eq!(t.notes(&who["asha"], "Recertification").await, 1);
    assert_eq!(seen(code.clone()).await["valid"], json!(true), "still valid until its last day");

    // Early: Asha completes it on time. Her new certificate replaces the old, which stays verifiable.
    finish(&t, &who["asha"], uid(&a2), &lessons).await;
    let new_cert = cert_of(uid(&a2)).await;
    assert_ne!(new_cert["id"], asha_cert["id"]);
    assert_eq!(new_cert["status"], json!("Valid"));
    let old = t.get("LmsCertificate", uid(&asha_cert)).await;
    assert_eq!((old["status"].clone(), old["superseded_by"].clone()), (json!("Superseded"), new_cert["id"].clone()));
    let v = seen(code).await;
    assert_eq!((v["valid"].clone(), v["status"].clone()), (json!(false), json!("Superseded")));
    assert_eq!(t.page(None, &format!("/certificates/{}", new_cert["verification_code"].as_str().unwrap())).await["certificate"]["valid"], json!(true));
    let page = t.call(None, "GET", &format!("/certificates/{}/view", asha_cert["verification_code"].as_str().unwrap())).await.unwrap();
    assert!(String::from_utf8_lossy(&page.body).contains("SUPERSEDED"), "the printed one says so");

    // Not near its end the day it was read, expired a day later: Ben's certificate, which nobody renewed,
    // reads expired on the public page as soon as its last day has passed, even before the upkeep says so.
    let ben_cert = cert_of(first[&email("ben")]).await;
    t.sql("update e_lms_certificate set expires_on = current_date - 1 where tenant_id = $1 and id = $2", uid(&ben_cert)).await;
    let v = seen(ben_cert["verification_code"].as_str().unwrap().to_string()).await;
    assert_eq!((v["valid"].clone(), v["status"].clone()), (json!(false), json!("Expired")));
    assert_eq!(t.get("LmsCertificate", uid(&ben_cert)).await["status"], json!("Valid"), "the upkeep has not run");
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, noon(today + Duration::days(40))).await.unwrap();
    assert_eq!(t.get("LmsCertificate", uid(&ben_cert)).await["status"], json!("Expired"));
    // Late: his recertification (made on the 26th, due on the 30th) is completed after the expiry.
    let b2 = t.list(&t.admin, "LmsEnrollment", json!({"learner": email("ben"), "cycle": 2})).await.unwrap();
    assert_eq!(b2.len(), 1);
    finish(&t, &who["ben"], uid(&b2[0]), &lessons).await;
    let renewed = cert_of(uid(&b2[0])).await;
    assert_eq!(t.get("LmsCertificate", uid(&ben_cert)).await["status"], json!("Superseded"), "an expired one is replaced the same way");
    assert_eq!(renewed["status"], json!("Valid"));

    // Chen's recertification is withdrawn: no third enrolment appears for the same expiry.
    let c2 = uid(&again("chen"));
    t.act(&who["chen"], "LmsEnrollment", c2, "withdraw", json!({})).await;
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, noon(today + Duration::days(41))).await.unwrap();
    assert_eq!(t.list(&t.admin, "LmsEnrollment", json!({"learner": email("chen")})).await.unwrap().len(), 2);

    // A course that does not re-enrol (0 days) lets its certificates expire and no more.
    let (plain, plain_lessons) =
        course_of(&t, &manager, "Plain", 1, json!({"issue_certificate": true, "certificate_valid_days": 10, "recertify_before_days": 0})).await;
    let p = enrol(&t, &manager, plain, &[&email("dee")]).await;
    finish(&t, &who["dee"], p[&email("dee")], &plain_lessons).await;
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, noon(today + Duration::days(60))).await.unwrap();
    assert_eq!(t.list(&t.admin, "LmsEnrollment", json!({"course": plain.to_string()})).await.unwrap().len(), 1);
    assert_eq!(cert_of(p[&email("dee")]).await["status"], json!("Expired"));
}

#[test]
fn enrolment_rules_by_role_and_group() {
    run(rules_for_users());
}

/// A rule enrols the users with a role (or in a group) once, at the upkeep: a new joiner next time, never
/// someone who is enrolled already, never twice; preview counts before it is switched on; someone who
/// stops matching is kept or, if the rule says so and they have not started, withdrawn; a draft course
/// takes nobody; a criterion the workspace does not know is refused.
async fn rules_for_users() {
    use chrono::Duration;
    let t = boot("rules", vec![], &[], |_| {}).await;
    let manager = t.user("manager@rules.test", "Mona Manager", "LMS Manager").await;
    let today = manager.today();
    let at = noon(today);
    let mut who = HashMap::new();
    for n in ["asha", "ben", "chen"] {
        who.insert(n, t.user(&format!("{n}@rules.test"), n, "Learner").await);
    }
    let teacher = t.user("teacher@rules.test", "Tara", "Instructor").await;
    let email = |n: &str| format!("{n}@rules.test");
    let (course, lessons) = course_of(&t, &manager, "Induction", 2, json!({"due_days": 30})).await;
    let by_hand = enrol(&t, &manager, course, &[&email("ben")]).await;

    let rule = |name: &str, criteria: Value, extra: Value| {
        let mut r = json!({"rule_name": name, "course": course.to_string(), "criteria": criteria});
        r.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap());
        r
    };
    // Refused: an unknown role, a field users do not have, employees without the HR app.
    let bad = t.try_insert(&manager, "LmsEnrollmentRule", rule("Bad", json!([{"field": "role", "value": "Nonesuch"}]), json!({}))).await;
    assert!(matches!(bad, Err(Error::Validation(_))));
    assert!(t.try_insert(&manager, "LmsEnrollmentRule", rule("Bad2", json!([{"field": "department", "value": "x"}]), json!({}))).await.is_err());
    assert!(t.try_insert(&manager, "LmsEnrollmentRule", rule("Bad3", json!([]), json!({"audience": "Employees"}))).await.is_err());
    // Only managers write rules.
    assert!(t.try_insert(&teacher, "LmsEnrollmentRule", rule("Mine", json!([]), json!({}))).await.is_err());

    let all = uid(&t
        .insert(
            &manager,
            "LmsEnrollmentRule",
            rule("All learners", json!([{"field": "role", "value": "Learner"}]), json!({"due_days": 14, "when_no_longer_matching": "Withdraw If Not Started"})),
        )
        .await);
    let preview = t.act(&manager, "LmsEnrollmentRule", all, "preview", json!({})).await;
    assert_eq!(
        (preview["matching"].clone(), preview["would_enrol"].clone(), preview["already_enrolled"].clone()),
        (json!(3), json!(2), json!(1)),
        "Ben is enrolled already"
    );
    // Switched off, it enrols nobody.
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, at).await.unwrap();
    assert_eq!(t.list(&t.admin, "LmsEnrollment", json!({"course": course.to_string()})).await.unwrap().len(), 1);
    t.update(&manager, "LmsEnrollmentRule", all, json!({"active": true})).await;
    for _ in 0..2 {
        ferrum_app_lms::maintenance_at(&t.k, t.tenant, at).await.unwrap();
    }
    let made = t.list(&t.admin, "LmsEnrollment", json!({"rule": all.to_string()})).await.unwrap();
    assert_eq!(made.iter().map(|r| r["learner"].as_str().unwrap().to_string()).collect::<BTreeSet<_>>(), BTreeSet::from([email("asha"), email("chen")]));
    assert!(made.iter().all(|r| r["due_date"] == json!((today + Duration::days(14)).to_string()) && r["status"] == json!("Active")), "N days after matching");
    assert_eq!(t.get("LmsEnrollment", by_hand[&email("ben")]).await["rule"], Value::Null, "an enrolment made by hand is left alone");
    assert_eq!(t.list(&t.admin, "LmsEnrollment", json!({"course": course.to_string()})).await.unwrap().len(), 3, "never twice");
    assert_eq!(t.notes(&who["asha"], "Enrolled").await, 1);
    assert_eq!(t.act(&manager, "LmsEnrollmentRule", all, "preview", json!({})).await["would_enrol"], json!(0));

    // A new joiner is enrolled at the next upkeep; the course's own due days apply when the rule has none.
    let dee = t.user("dee@rules.test", "dee", "Learner").await;
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, at).await.unwrap();
    assert_eq!(t.list(&t.admin, "LmsEnrollment", json!({"learner": email("dee")})).await.unwrap().len(), 1);
    assert_eq!(t.notes(&dee, "Enrolled").await, 1);

    // Stopping to match: Chen has started, Asha has not. Withdrawn only when not started.
    let chen_e = made.iter().find(|r| r["learner"] == json!(email("chen"))).map(uid).unwrap();
    t.act(&who["chen"], "LmsEnrollment", chen_e, "complete_lesson", json!({"lesson": lessons[0].to_string()})).await;
    for n in ["asha", "chen"] {
        t.sql("delete from user_role where tenant_id = $1 and user_id = $2", who[n].user).await;
    }
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, at).await.unwrap();
    let status = |n: &str| t.list(&t.admin, "LmsEnrollment", json!({"learner": email(n), "course": course.to_string()}));
    assert_eq!(status("asha").await.unwrap()[0]["status"], json!("Withdrawn"));
    assert_eq!(status("chen").await.unwrap()[0]["status"], json!("Active"), "started: kept");
    assert_eq!(status("ben").await.unwrap()[0]["status"], json!("Active"), "not the rule's");

    // By group, keeping whoever leaves; a draft course takes nobody.
    t.sql(
        "insert into scim_group (tenant_id, id, display_name) values ($1, '00000000-0000-0000-0000-0000000000a1', 'Night shift') on conflict do nothing",
        Uuid::nil(),
    )
    .await;
    t.sql("insert into scim_group_member (tenant_id, group_id, user_id) values ($1, '00000000-0000-0000-0000-0000000000a1', $2)", dee.user).await;
    let (other, _) = course_of(&t, &manager, "Night Safety", 1, json!({})).await;
    let night = json!({"rule_name": "Night", "course": other.to_string(), "active": true, "criteria": [{"field": "group", "value": "Night shift"}]});
    t.insert(&manager, "LmsEnrollmentRule", night).await;
    let (draft, _) = course_of(&t, &manager, "Draft", 1, json!({})).await;
    t.update(&manager, "LmsCourse", draft, json!({"status": "Draft"})).await;
    let wip = uid(&t.insert(&manager, "LmsEnrollmentRule", json!({"rule_name": "WIP", "course": draft.to_string(), "active": true, "criteria": []})).await);
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, at).await.unwrap();
    let night_made = t.list(&t.admin, "LmsEnrollment", json!({"course": other.to_string()})).await.unwrap();
    assert_eq!(night_made.iter().map(|r| r["learner"].clone()).collect::<Vec<_>>(), vec![json!(email("dee"))]);
    assert_eq!(night_made[0]["due_date"], Value::Null, "no due days anywhere");
    assert_eq!(t.list(&t.admin, "LmsEnrollment", json!({"course": draft.to_string()})).await.unwrap().len(), 0);
    assert_eq!(t.act(&manager, "LmsEnrollmentRule", wip, "preview", json!({})).await["open_courses"], json!(0));
    // Without HR there are no teams: only LMS managers run the team report, and they see everyone.
    let no_params = HashMap::new();
    assert!(matches!(ferrum_domain::reports::run(&t.k, &who["ben"], "lms_team_training", &no_params).await, Err(Error::Forbidden(_))));
    assert!(ferrum_domain::reports::run(&t.k, &manager, "lms_team_training", &no_params).await.unwrap()["rows"].as_array().unwrap().len() >= 3);
    t.sql("delete from scim_group_member where tenant_id = $1 and user_id = $2", dee.user).await;
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, at).await.unwrap();
    assert_eq!(t.list(&t.admin, "LmsEnrollment", json!({"course": other.to_string()})).await.unwrap()[0]["status"], json!("Active"), "Keep is the default");
}

/// A workspace with Learn and the HR app (and a company to employ people in).
/// Learn with HR registered as an app and the Learn and People connector installed: what a completed course asks of HR
/// goes through the gate. `uses` replaces the version range the connector declares for HR's operations.
async fn boot_hr_linked(slug: &str, versions: Option<&str>) -> (T, Uuid) {
    let mut extra = ferrum_app_erp::packages().expect("ERP's packages");
    extra.extend(ferrum_app_hr::packages().expect("HR's packages"));
    extra.extend(ferrum_app_lms::packages().expect("app packages").into_iter().filter(|p| p.name() == "lms_hr").map(|mut p| {
        if let Some(v) = versions {
            p.manifest.uses.iter_mut().for_each(|u| u.version = v.to_string());
        }
        p
    }));
    let t = boot(slug, extra, &["hr", "lms_hr"], |h| {
        h.app("erp", &[], ferrum_app_erp::register);
        h.own("erp", &ferrum_app_erp::packages().unwrap().iter().map(|p| p.name().to_string()).collect::<Vec<_>>());
        h.app("hr", &[], ferrum_app_hr::register);
        h.own("hr", &ferrum_app_hr::packages().unwrap().iter().map(|p| p.name().to_string()).collect::<Vec<_>>());
    })
    .await;
    let inr = t.list(&t.admin, "Currency", json!({"code": "INR"})).await.unwrap().remove(0);
    let company = uid(&t.insert(&t.admin, "Company", json!({"company_name": "Acme Works", "abbr": "AW", "default_currency": inr["id"]})).await);
    (t, company)
}

async fn boot_hr(slug: &str) -> (T, Uuid) {
    let mut extra = ferrum_app_erp::packages().expect("ERP's packages");
    extra.extend(ferrum_app_hr::packages().expect("HR's packages"));
    let t = boot(slug, extra, &["hr"], |h| {
        h.app("erp", &[], ferrum_app_erp::register);
        h.own("erp", &ferrum_app_erp::packages().unwrap().iter().map(|p| p.name().to_string()).collect::<Vec<_>>());
        ferrum_app_hr::register(h);
    })
    .await;
    let inr = t.list(&t.admin, "Currency", json!({"code": "INR"})).await.unwrap().remove(0);
    let company = uid(&t.insert(&t.admin, "Company", json!({"company_name": "Acme Works", "abbr": "AW", "default_currency": inr["id"]})).await);
    (t, company)
}

#[test]
fn enrolment_rules_by_employee() {
    run(rules_for_employees());
}

/// With HR installed, a rule matches the active employees who sign in by their department, branch and the
/// like (by name or id), links to the employee rather than copying it, and follows a transfer: the
/// employee who moves out stops matching, one who moves in or joins is enrolled at the next upkeep.
async fn rules_for_employees() {
    let (t, company) = boot_hr("rulehr").await;
    let manager = t.user("manager@rulehr.test", "Mona Manager", "LMS Manager").await;
    let at = noon(manager.today());
    let mut who = HashMap::new();
    for n in ["asha", "ben", "chen", "dee", "eli"] {
        who.insert(n, t.user(&format!("{n}@rulehr.test"), n, "Learner").await);
    }
    let email = |n: &str| format!("{n}@rulehr.test");
    let dept = |name: &str| {
        let (t, name) = (&t, name.to_string());
        async move { uid(&t.insert(&t.admin, "Department", json!({"department_name": name, "company": company.to_string()})).await) }
    };
    let (safety, sales) = (dept("Safety").await, dept("Sales").await);
    let north = uid(&t.insert(&t.admin, "Branch", json!({"branch_name": "North"})).await);
    let south = uid(&t.insert(&t.admin, "Branch", json!({"branch_name": "South"})).await);
    let staff = |name: &str, user: Option<&str>, d: Uuid, b: Uuid, extra: Value| {
        let mut e =
            json!({"first_name": name, "company": company.to_string(), "date_of_joining": "2024-06-01", "department": d.to_string(), "branch": b.to_string()});
        if let Some(u) = user {
            e["user"] = json!(email(u));
        }
        e.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap());
        t.insert(&t.admin, "Employee", e)
    };
    staff("Asha", Some("asha"), safety, north, json!({})).await;
    let ben = uid(&staff("Ben", Some("ben"), safety, south, json!({})).await);
    staff("Chen", Some("chen"), sales, north, json!({})).await;
    staff("Nobody", None, safety, north, json!({})).await;
    staff("Dee", Some("dee"), safety, north, json!({"status": "Inactive"})).await;

    let (course, lessons) = course_of(&t, &manager, "Workshop Safety", 1, json!({})).await;
    let rule = |name: &str, criteria: Value| json!({"rule_name": name, "course": course.to_string(), "audience": "Employees", "criteria": criteria, "when_no_longer_matching": "Withdraw If Not Started"});
    for (field, value) in [("department", "Nonesuch"), ("bank_account_no", "1"), ("nonesuch", "x")] {
        assert!(
            matches!(t.try_insert(&manager, "LmsEnrollmentRule", rule("Bad", json!([{"field": field, "value": value}]))).await, Err(Error::Validation(_))),
            "{field}"
        );
    }
    let id = uid(&t.insert(&manager, "LmsEnrollmentRule", rule("Safety staff", json!([{"field": "department", "value": "safety"}]))).await);
    let north_only = uid(&t
        .insert(
            &manager,
            "LmsEnrollmentRule",
            rule("North safety", json!([{"field": "department", "value": safety.to_string()}, {"field": "branch", "value": "North"}])),
        )
        .await);
    let preview = |r: Uuid| t.act(&manager, "LmsEnrollmentRule", r, "preview", json!({}));
    assert_eq!(preview(id).await["matching"], json!(2), "Asha and Ben: Dee is inactive, Nobody has no sign-in, Chen is in Sales");
    assert_eq!(preview(north_only).await["matching"], json!(1));
    t.update(&manager, "LmsEnrollmentRule", id, json!({"active": true})).await;
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, at).await.unwrap();
    let who_is = || async {
        t.list(&t.admin, "LmsEnrollment", json!({"course": course.to_string(), "status": "Active"}))
            .await
            .unwrap()
            .iter()
            .map(|r| r["learner"].as_str().unwrap().to_string())
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(who_is().await, BTreeSet::from([email("asha"), email("ben")]));

    // Ben moves to Sales, Chen to Safety, and Eli joins Safety: the next upkeep follows.
    t.update(&t.admin, "Employee", ben, json!({"department": sales.to_string()})).await;
    staff("Eli", Some("eli"), safety, south, json!({})).await;
    let chen = t.list(&t.admin, "Employee", json!({"user": email("chen")})).await.unwrap().remove(0);
    t.update(&t.admin, "Employee", uid(&chen), json!({"department": safety.to_string()})).await;
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, at).await.unwrap();
    assert_eq!(who_is().await, BTreeSet::from([email("asha"), email("chen"), email("eli")]));
    let ben_e = t.list(&t.admin, "LmsEnrollment", json!({"learner": email("ben")})).await.unwrap();
    assert_eq!(ben_e[0]["status"], json!("Withdrawn"), "moved out and not started");
    // Moving back does not enrol him a second time: he is withdrawn, not forgotten.
    t.update(&t.admin, "Employee", ben, json!({"department": safety.to_string()})).await;
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, at).await.unwrap();
    assert_eq!(t.list(&t.admin, "LmsEnrollment", json!({"learner": email("ben")})).await.unwrap().len(), 1);
    let _ = lessons;
}

#[test]
fn training_programme() {
    run(programme());
}

/// A programme's rule enrols its audience in each open course with that course's own due days; the
/// report shows every person and course (those not enrolled yet too) with state, dates and totals; and
/// only the courses marked to repeat are enrolled again when their certificates near expiry.
async fn programme() {
    use chrono::Duration;
    let t = boot("prog", vec![], &[], |_| {}).await;
    let manager = t.user("manager@prog.test", "Mona Manager", "LMS Manager").await;
    let mut who = HashMap::new();
    for n in ["asha", "ben"] {
        who.insert(n, t.user(&format!("{n}@prog.test"), n, "Learner").await);
    }
    let email = |n: &str| format!("{n}@prog.test");
    let today = manager.today();
    let day = |n: i64| (today + Duration::days(n)).to_string();
    let valid = json!({"issue_certificate": true, "certificate_valid_days": 30, "recertify_before_days": 5});
    let (fire, fire_l) = course_of(&t, &manager, "Fire Drill", 1, valid.clone()).await;
    let (data, data_l) = course_of(&t, &manager, "Data Handling", 1, valid).await;
    let (later, _) = course_of(&t, &manager, "Not Ready", 1, json!({})).await;
    t.update(&manager, "LmsCourse", later, json!({"status": "Draft"})).await;
    let prog = |courses: Value| json!({"programme_name": "Annual compliance", "courses": courses});
    assert!(t.try_insert(&manager, "LmsProgramme", prog(json!([{"course": fire.to_string()}, {"course": fire.to_string()}]))).await.is_err(), "a course once");
    let programme = uid(&t
        .insert(
            &manager,
            "LmsProgramme",
            prog(json!([
                {"course": fire.to_string(), "due_days": 7, "repeats": true},
                {"course": data.to_string(), "due_days": 20, "repeats": false},
                {"course": later.to_string(), "due_days": 5},
            ])),
        )
        .await);
    assert!(
        t.try_insert(&manager, "LmsEnrollmentRule", json!({"rule_name": "Both", "course": fire.to_string(), "programme": programme.to_string()}))
            .await
            .is_err()
    );
    assert!(t.try_insert(&manager, "LmsEnrollmentRule", json!({"rule_name": "Neither"})).await.is_err());
    let rule = uid(&t
        .insert(
            &manager,
            "LmsEnrollmentRule",
            json!({"rule_name": "Everyone", "programme": programme.to_string(), "active": true, "criteria": [{"field": "role", "value": "Learner"}]}),
        )
        .await);
    let p = t.act(&manager, "LmsEnrollmentRule", rule, "preview", json!({})).await;
    assert_eq!(
        (p["matching"].clone(), p["would_enrol"].clone(), p["enrolments"].clone(), p["open_courses"].clone()),
        (json!(2), json!(2), json!(4), json!(2)),
        "two people, two open courses"
    );
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, noon(today)).await.unwrap();
    let mine = |c: Uuid, n: &str| t.list(&t.admin, "LmsEnrollment", json!({"course": c.to_string(), "learner": email(n)}));
    let (a_fire, a_data, b_fire) = (mine(fire, "asha").await.unwrap(), mine(data, "asha").await.unwrap(), mine(fire, "ben").await.unwrap());
    assert_eq!((a_fire[0]["due_date"].clone(), a_data[0]["due_date"].clone()), (json!(day(7)), json!(day(20))), "each course's own offset");
    assert_eq!((a_fire[0]["programme"].clone(), a_fire[0]["rule"].clone()), (json!(programme.to_string()), json!(rule.to_string())));

    let report = |as_of: i64| {
        let (t, params) = (&t, [("programme", programme.to_string()), ("as_of", day(as_of))]);
        let manager = manager.clone();
        async move { t.report(&manager, "lms_programme_status", &params).await }
    };
    let r = report(0).await;
    assert_eq!(r["rows"].as_array().unwrap().len(), 6, "each person and each course, enrolled or not");
    assert_eq!((r["totals"]["not_enrolled"].clone(), r["totals"]["not_started"].clone()), (json!(2), json!(4)));
    finish(&t, &who["asha"], uid(&a_fire[0]), &fire_l).await;
    finish(&t, &who["asha"], uid(&a_data[0]), &data_l).await;
    finish(&t, &who["ben"], uid(&b_fire[0]), &fire_l).await;
    let r = report(21).await;
    let state = |r: &Value, n: &str, c: &str| {
        r["rows"].as_array().unwrap().iter().find(|x| x["learner"] == json!(email(n)) && x["course_title"] == json!(c)).map(|x| x["state"].clone()).unwrap()
    };
    assert_eq!(state(&r, "asha", "Fire Drill"), json!("Completed"));
    assert_eq!(state(&r, "ben", "Data Handling"), json!("Overdue"), "due on the 20th");
    assert_eq!(state(&r, "ben", "Not Ready"), json!("Not Enrolled"));
    let tot = &r["totals"];
    assert_eq!((tot["completed"].clone(), tot["overdue"].clone(), tot["enrolments"].clone()), (json!(3), json!(1), json!(6)));
    assert_eq!(tot["completion_rate"].as_str().map(|v| v.parse::<f64>().unwrap()), Some(50.0));
    let overdue = r["rows"].as_array().unwrap().iter().find(|x| x["state"] == json!("Overdue")).unwrap();
    assert_eq!(overdue["days_overdue"], json!(1));

    // Near expiry: only the course that repeats is enrolled again, in the same programme.
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, noon(today + Duration::days(26))).await.unwrap();
    assert_eq!(mine(data, "asha").await.unwrap().len(), 1, "Data Handling does not repeat");
    let again = mine(fire, "asha").await.unwrap();
    let c2 = again.iter().find(|r| r["cycle"] == json!(2)).expect("the repeat");
    assert_eq!((c2["programme"].clone(), c2["rule"].clone(), c2["due_date"].clone()), (json!(programme.to_string()), json!(rule.to_string()), json!(day(30))));
    let r = report(26).await;
    assert_eq!(state(&r, "asha", "Fire Drill"), json!("Not Started"), "the latest cycle is the one shown");
}

#[test]
fn my_teams_training() {
    run(team());
}

/// With HR, a manager's report lists the enrolments of the people who report to them, one level, and no
/// one else's, whatever parameters they send; LMS managers see everyone or one team; a completed
/// course lands on the employee's HR training record. Without HR only LMS managers run it.
async fn team() {
    use chrono::Duration;
    let (t, company) = boot_hr_linked("team", None).await;
    let manager = t.user("manager@team.test", "Mona Manager", "LMS Manager").await;
    let mut who = HashMap::new();
    for n in ["maya", "esha", "omar", "pia", "olga", "zoe", "sam"] {
        who.insert(n, t.user(&format!("{n}@team.test"), n, "Learner").await);
    }
    let email = |n: &str| format!("{n}@team.test");
    let person = |n: &str, boss: Option<Uuid>| {
        let mut e = json!({"first_name": n, "company": company.to_string(), "date_of_joining": "2024-06-01", "user": email(n)});
        if let Some(b) = boss {
            e["reports_to"] = json!(b.to_string());
        }
        t.insert(&t.admin, "Employee", e)
    };
    let maya = uid(&person("maya", None).await);
    let olga = uid(&person("olga", None).await);
    let esha = uid(&person("esha", Some(maya)).await);
    let omar = uid(&person("omar", Some(maya)).await);
    person("pia", Some(olga)).await;
    person("zoe", Some(esha)).await;
    person("sam", None).await;
    let _ = omar;

    let (course, lessons) =
        course_of(&t, &manager, "Workplace Safety", 1, json!({"issue_certificate": true, "certificate_valid_days": 365, "due_days": 14})).await;
    let names = ["maya", "esha", "omar", "pia", "olga", "zoe"];
    let made = enrol(&t, &manager, course, &names.map(email).iter().map(String::as_str).collect::<Vec<_>>()).await;
    let team_of = |ctx: Ctx, params: Vec<(&'static str, String)>| {
        let t = &t;
        async move {
            let p: HashMap<String, String> = params.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
            let r = ferrum_domain::reports::run(&t.k, &ctx, "lms_team_training", &p).await.unwrap_or_else(|e| panic!("team report: {e:?}"));
            let rows =
                r["rows"].as_array().unwrap().iter().map(|x| x["learner"].as_str().unwrap().trim_end_matches("@team.test").to_string()).collect::<Vec<_>>();
            (rows, r)
        }
    };
    let (rows, r) = team_of(who["maya"].clone(), vec![]).await;
    assert_eq!(rows, ["esha", "omar"], "her two reports: not Zoe (one level), not Pia, not herself");
    assert_eq!(r["totals"]["people"], json!(2));
    assert_eq!(r["rows"][0]["due_date"], json!((manager.today() + Duration::days(14)).to_string()));
    assert_eq!(r["rows"][0]["state"], json!("Not Started"));
    let (rows, _) = team_of(who["olga"].clone(), vec![]).await;
    assert_eq!(rows, ["pia"]);
    // Asking for another team gets the caller's own, not that one.
    let (rows, _) = team_of(who["maya"].clone(), vec![("manager", email("olga"))]).await;
    assert_eq!(rows, ["esha", "omar"]);
    assert!(team_of(who["sam"].clone(), vec![]).await.0.is_empty(), "no one reports to Sam");
    assert!(team_of(who["pia"].clone(), vec![]).await.0.is_empty());
    let (rows, _) = team_of(manager.clone(), vec![]).await;
    assert_eq!(rows.len(), 6, "an LMS manager sees everyone");
    let (rows, _) = team_of(manager.clone(), vec![("manager", email("olga"))]).await;
    assert_eq!(rows, ["pia"], "or one team");
    // Her reports' state shows on the team report after they act: Esha finishes.
    finish(&t, &who["esha"], made[&email("esha")], &lessons).await;
    let (_, r) = team_of(who["maya"].clone(), vec![]).await;
    assert_eq!(r["rows"][0]["state"], json!("Completed"));
    assert_eq!(r["totals"]["completed"], json!(1));

    // The completed course is on Esha's HR training record, valid as long as the certificate.
    let records = t.list(&t.admin, "TrainingRecord", json!({"employee": esha.to_string()})).await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["program_name"], json!("Workplace Safety"));
    assert_eq!(records[0]["completed_on"], json!(manager.today().to_string()));
    assert_eq!(records[0]["valid_until"], json!((manager.today() + Duration::days(365)).to_string()));
    assert_eq!(t.list(&t.admin, "TrainingRecord", json!({})).await.unwrap().len(), 1, "nobody else's");
    assert_eq!(t.list(&t.admin, "TrainingProgram", json!({})).await.unwrap().len(), 1);
}

// ───────────────────────────── outside people sign up on a course page ─────────────────────────────

#[test]
fn outside_people_sign_up_and_take_courses() {
    run(portal_sign_up());
}

/// Someone with no account signs up on a public course page (the course passed along), confirms the
/// mailed code and is an Online Learner enrolled in it; they reach their own records and the course's
/// lessons, never another learner's, the question bank or an internal course; a course that cannot be
/// signed up for enrols nobody; coming back, they sign in with a code and find their courses.
async fn portal_sign_up() {
    use ferrum_kernel::auth::SignIn;
    use ferrum_kernel::portal_signup::{PortalSignup, SignupRequest};
    let t = boot_with("portal", vec![], &[], |_| {}, Some(Arc::new(NoMail))).await;
    let teacher = t.user("teacher@portal.test", "Tara Teacher", "Instructor").await;
    let bob = t.user("bob@portal.test", "Bob Member", "Learner").await;
    let (course, lessons) = course_of(&t, &teacher, "Open Rust", 2, json!({"visibility": "Public"})).await;
    let (internal, _) = course_of(&t, &teacher, "Staff Rust", 1, json!({})).await;
    let draft = uid(&t.insert(&teacher, "LmsCourse", json!({"title": "Later Rust", "visibility": "Public"})).await);
    let bank = uid(&t
        .insert(
            &teacher,
            "LmsQuestion",
            json!({"question": "2+2?", "course": course.to_string(), "question_type": "Short Answer",
        "accepted_answers": [{"answer": "4"}]}),
        )
        .await);
    let bobs = enrol(&t, &teacher, course, &["bob@portal.test"]).await["bob@portal.test"];

    // Off until the workspace turns sign-up on for the role, passing the course.
    assert_eq!(t.page(None, "courses/open-rust").await["course"]["signup"], Value::Null);
    t.k.set_portal_signup(&t.admin, "Online Learner", Some(&PortalSignup { domains: vec![], passes: vec!["course".into()] })).await.expect("sign-up on");
    let page = t.page(None, "courses/open-rust").await["course"].clone();
    assert_eq!(page["signup"], json!({"role": "Online Learner", "passes": {"course": "open-rust"}}));

    let ask = |email: &str, course: &str| SignupRequest {
        tenant: "portal".into(),
        role: "Online Learner".into(),
        name: "Ann Outside".into(),
        email: email.into(),
        passes: json!({"course": course}).as_object().cloned().unwrap(),
    };
    t.k.request_portal_signup(&ask("ann@outside.test", "open-rust"), "10.1.1.1").await.expect("asked");
    let code = mailed_code(&t, "ann@outside.test").await;
    let SignIn::Session(s) = t.k.sign_in_with_code("portal", "ann@outside.test", &code).await.expect("confirmed") else { panic!("a session") };
    drain(&t.k).await;
    let ann = t.k.load_ctx(t.tenant, s.user, None, "it".into()).await.unwrap();
    assert_eq!((ann.roles.clone(), ann.outside), (vec!["Online Learner".to_string()], true));

    // Enrolled in the course passed, once, and reaching only her own records.
    let mine = t.list(&ann, "LmsEnrollment", json!({})).await.expect("her enrolments");
    assert_eq!(mine.len(), 1);
    assert_eq!((mine[0]["course"].clone(), mine[0]["learner"].clone()), (json!(course.to_string()), json!("ann@outside.test")));
    let enrolment = uid(&mine[0]);
    assert!(t.k.get(&ann, "LmsEnrollment", bobs, false).await.is_err(), "nobody else's enrolment");
    for secret in ["LmsQuestion", "LmsQuiz", "LmsLesson", "LmsChapter", "LmsAssignment", "LmsCohort", "LmsSettings"] {
        assert!(t.list(&ann, secret, json!({})).await.is_err(), "{secret} is course administration");
    }
    assert!(t.k.get(&ann, "LmsQuestion", bank, false).await.is_err());
    let courses = t.list(&ann, "LmsCourse", json!({})).await.unwrap();
    assert_eq!(courses.iter().map(|c| c["title"].as_str().unwrap()).collect::<Vec<_>>(), vec!["Open Rust"], "published public courses only");

    // Learn's own pages: her dashboard, the course's lessons, progress by her own action.
    let dash = t.page(Some(&ann), "dashboard").await;
    assert_eq!(dash["courses"][0]["course"]["slug"], json!("open-rust"));
    assert_eq!(t.page(Some(&ann), &format!("lessons/{}", lessons[0])).await["lesson"]["title"], json!("Lesson 1"));
    let done = t.act(&ann, "LmsEnrollment", enrolment, "complete_lesson", json!({"lesson": lessons[0].to_string()})).await;
    assert_eq!(dec(&done["progress_percent"]), n("50"));
    let catalog = t.page(Some(&ann), "catalog").await;
    assert!(catalog["courses"].as_array().unwrap().iter().all(|c| c["slug"] != json!("staff-rust")), "the public catalog");
    assert!(t.call(Some(&ann), "GET", "courses/staff-rust").await.is_err(), "an internal course is not hers to see");
    assert!(t.try_insert(&ann, "LmsEnrollment", json!({"course": internal.to_string()})).await.is_err(), "nor to enrol in");
    assert!(t.call(Some(&ann), "GET", &format!("teaching/courses/{course}/roster")).await.is_err(), "no roster");
    assert!(t.page(Some(&bob), "catalog").await["courses"].as_array().unwrap().iter().any(|c| c["slug"] == json!("staff-rust")), "members still do");

    // A course that takes no sign-up (a draft) enrols nobody; the person is still made.
    t.k.request_portal_signup(&ask("cy@outside.test", "later-rust"), "10.1.1.2").await.expect("asked");
    let code = mailed_code(&t, "cy@outside.test").await;
    t.k.sign_in_with_code("portal", "cy@outside.test", &code).await.expect("confirmed");
    drain(&t.k).await;
    assert_eq!(t.count("select count(*) from e_lms_enrollment where tenant_id = $1 and course = $2 and learner = $3", draft, "cy@outside.test").await, 0);
    assert_eq!(t.count("select count(*) from e_lms_enrollment where tenant_id = $1 and $2 is not null and learner = $3", draft, "cy@outside.test").await, 0);

    // Coming back: a sign-in code, and her courses are there.
    t.k.send_sign_in_code("portal", "ann@outside.test").await.expect("code sent");
    let code = mailed_code(&t, "ann@outside.test").await;
    let SignIn::Session(again) = t.k.sign_in_with_code("portal", "ann@outside.test", &code).await.expect("signed in") else { panic!("a session") };
    assert_eq!(again.user, s.user, "the same person");
    drain(&t.k).await;
    assert_eq!(t.list(&ann, "LmsEnrollment", json!({})).await.unwrap().len(), 1, "still one enrolment");
    assert_eq!(dec(&t.page(Some(&ann), "dashboard").await["courses"][0]["progress_percent"]), n("50"));
}

// ───────────────────────────── questions, grading by people and rubrics ─────────────────────────────

#[test]
fn question_types_manual_grading_and_rubrics() {
    run(assessment());
}

/// Every question type in one quiz with partial credit, negative marking and a second grader, one
/// question drawn from the bank by category and kept with the attempt; the keys never reach the
/// learner; essays and files wait for people, two graders who differ are settled by a third, and the
/// result is final, revealed and rubric-filled only then; an assignment graded with its rubric.
async fn assessment() {
    let t = boot("assess", vec![], &[], |_| {}).await;
    t.k.set_file_store(Arc::new(MemFiles(Mutex::new(HashMap::new()))));
    let manager = t.user("manager@assess.test", "Mona Manager", "LMS Manager").await;
    let teacher = t.user("teacher@assess.test", "Tara Teacher", "Instructor").await;
    let tom = t.user("tom@assess.test", "Tom Tutor", "Instructor").await;
    let asha = t.user("asha@assess.test", "Asha Rao", "Learner").await;
    let course = uid(&t
        .insert(&teacher, "LmsCourse", json!({"title": "Physics", "instructors": [{"instructor": "teacher@assess.test"}, {"instructor": "tom@assess.test"}]}))
        .await);
    let c = course.to_string();
    let q = |v: Value| {
        let mut v = v;
        v["course"] = json!(c);
        v
    };
    let rubric = t
        .insert(
            &teacher,
            "LmsRubric",
            q(json!({"title": "Essay", "criteria": [{"criterion": "Argument"}, {"criterion": "Style"}],
            "levels": [{"criterion": "Argument", "level": "Strong", "points": "6"}, {"criterion": "Argument", "level": "Weak", "points": "2"},
                       {"criterion": "Style", "level": "Clear", "points": "4"}, {"criterion": "Style", "level": "Muddled", "points": "1"}]})),
        )
        .await;
    assert_eq!(dec(&rubric["max_points"]), n("10"));
    let rubric = uid(&rubric);
    assert!(
        t.try_insert(
            &teacher,
            "LmsRubric",
            q(json!({"title": "Bad", "criteria": [{"criterion": "A"}], "levels": [{"criterion": "B", "level": "x", "points": "1"}]}))
        )
        .await
        .is_err()
    );
    let hard = uid(&t.insert(&teacher, "LmsQuestionCategory", json!({"category_name": "Hard"})).await);

    // The bank, each type checked as it is written.
    assert!(
        field_error(
            t.try_insert(
                &teacher,
                "LmsQuestion",
                q(json!({"question": "No blanks here", "question_type": "Fill in the Blanks",
        "accepted_answers": [{"answer": "x", "blank": 1}]}))
            )
            .await,
            "question"
        )
        .contains("[[1]]")
    );
    assert!(
        t.try_insert(&teacher, "LmsQuestion", q(json!({"question": "Match", "question_type": "Matching", "options": [{"option": "a"}, {"option": "b"}]})))
            .await
            .is_err()
    );
    let ins = |v: Value| {
        let t = &t;
        let teacher = &teacher;
        async move { uid(&t.insert(teacher, "LmsQuestion", v).await) }
    };
    let short = ins(q(json!({"question": "The colour of ash?", "question_type": "Short Answer", "accepted_answers": [{"answer": "grey"}, {"answer": "gr?y", "pattern": true}]}))).await;
    let numeric = ins(q(json!({"question": "g in m/s²?", "question_type": "Numeric", "numeric_answer": "9.81", "tolerance": "0.05"}))).await;
    let order = ins(q(json!({"question": "Smallest first", "question_type": "Ordering",
        "options": [{"option": "Quark"}, {"option": "Proton"}, {"option": "Atom"}, {"option": "Molecule"}]})))
    .await;
    let matching = ins(q(json!({"question": "Units", "question_type": "Matching",
        "options": [{"option": "Force", "match_text": "Newton"}, {"option": "Energy", "match_text": "Joule"}, {"option": "Power", "match_text": "Watt"}]})))
    .await;
    let blanks = ins(q(json!({"question": "The [[1]] of France is [[2]].", "question_type": "Fill in the Blanks",
        "accepted_answers": [{"answer": "capital", "blank": 1}, {"answer": "Paris", "blank": 2}, {"answer": "par*", "pattern": true, "blank": 2}]})))
    .await;
    let multi = ins(q(json!({"question": "Leptons?", "question_type": "Multiple Choice",
        "options": [{"option": "Electron", "is_correct": true}, {"option": "Muon", "is_correct": true}, {"option": "Tau", "is_correct": true}, {"option": "Pion"}]}))).await;
    let essay = ins(q(json!({"question": "Why is the sky blue?", "question_type": "Essay", "points": "4", "rubric": rubric.to_string()}))).await;
    let file = ins(q(json!({"question": "Upload your lab sheet", "question_type": "File Upload", "points": "2"}))).await;
    let hard1 =
        ins(q(json!({"question": "Hard one", "category": hard.to_string(), "options": [{"option": "Right", "is_correct": true}, {"option": "Wrong"}]}))).await;
    let hard2 =
        ins(q(json!({"question": "Hard two", "category": hard.to_string(), "options": [{"option": "Right", "is_correct": true}, {"option": "Wrong"}]}))).await;

    let listed: Vec<Value> = [short, numeric, order, matching, blanks, multi, essay, file].iter().map(|x| json!({"question": x.to_string()})).collect();
    let quiz = json!({"title": "Mixed", "course": c, "passing_percentage": "50", "partial_credit": true, "negative_marking": "25", "second_marking": true,
        "show_answers": "After Each Attempt", "questions": listed});
    let mut too_many = quiz.clone();
    too_many["draws"] = json!([{"category": hard.to_string(), "count": 3}]);
    assert!(field_error(t.try_insert(&teacher, "LmsQuiz", too_many).await, "count").contains("has 2"));
    let mut quiz = quiz;
    quiz["draws"] = json!([{"category": hard.to_string(), "count": 1}]);
    let quiz = t.insert(&teacher, "LmsQuiz", quiz).await;
    assert_eq!(quiz["question_count"], json!(9));
    let quiz = uid(&quiz);
    let assignment = uid(&t.insert(&teacher, "LmsAssignment", json!({"title": "Report", "course": c, "max_score": "20", "rubric": rubric.to_string()})).await);
    let (_, lessons) = t
        .chapter(
            &teacher,
            course,
            "Tests",
            &[
                json!({"title": "Quiz", "lesson_type": "Quiz", "quiz": quiz.to_string()}),
                json!({"title": "Report", "lesson_type": "Assignment", "assignment": assignment.to_string()}),
            ],
        )
        .await;
    t.update(&teacher, "LmsCourse", course, json!({"status": "Published"})).await;
    let enrolment = enrol(&t, &teacher, course, &["asha@assess.test"]).await["asha@assess.test"];

    // The attempt: what it asks is kept; nothing of a key reaches the learner, in any answer she gets.
    let started = t.act(&asha, "LmsEnrollment", enrolment, "start_quiz", json!({"quiz": quiz.to_string()})).await;
    let attempt = started["attempt"].clone();
    let aid = vid(&attempt["id"]);
    let asked: BTreeSet<String> = attempt["answers"].as_array().unwrap().iter().map(|r| r["question"].as_str().unwrap().to_string()).collect();
    assert_eq!(asked.len(), 9);
    let drawn = if asked.contains(&hard1.to_string()) { hard1 } else { hard2 };
    assert!(asked.contains(&drawn.to_string()) && !(asked.contains(&hard1.to_string()) && asked.contains(&hard2.to_string())), "one drawn");
    let lesson_page = t.page(Some(&asha), &format!("lessons/{}", lessons[0])).await;
    let own_record = Value::Object(t.k.get(&asha, "LmsQuizAttempt", aid, false).await.expect("her attempt"));
    let listed_records = Value::Array(t.list(&asha, "LmsQuizAttempt", json!({})).await.unwrap().into_iter().map(Value::Object).collect());
    for seen in [&started, &lesson_page, &own_record, &listed_records] {
        let text = seen.to_string();
        for secret in ["9.81", "Paris", "capital", "grey", "gr?y", "par*", "\"is_correct\":true"] {
            assert!(!text.contains(secret), "the learner sees {secret}");
        }
    }
    let ordered: Vec<String> = row(&attempt, order)["options"].as_array().unwrap().iter().map(|o| o["text"].as_str().unwrap().to_string()).collect();
    assert_ne!(ordered, vec!["Quark", "Proton", "Atom", "Molecule"], "never shown in the right order");
    assert!(t.list(&asha, "LmsRubric", json!({})).await.is_err() && t.list(&asha, "LmsQuestionCategory", json!({})).await.is_err());

    // Her answers.
    let k_ = |qid: Uuid, text: &str| key(&attempt, qid, text);
    let choice = |list: &str, text: &str| {
        row(&attempt, matching)[list].as_array().unwrap().iter().find(|o| o["text"] == json!(text)).unwrap()["key"].as_str().unwrap().to_string()
    };
    let sheet = vid(&t.k.store_file(&asha, None, "lab.pdf", "application/pdf", b"%PDF-1.4 lab").await.unwrap()["id"]);
    let theirs = vid(&t.k.store_file(&teacher, None, "other.pdf", "application/pdf", b"%PDF-1.4 x").await.unwrap()["id"]);
    let mut answers = Map::new();
    answers.insert(short.to_string(), json!("Gray"));
    answers.insert(numeric.to_string(), json!("9.8"));
    answers.insert(order.to_string(), json!(["Quark", "Proton", "Atom", "Molecule"].iter().map(|x| k_(order, x)).collect::<Vec<_>>()));
    answers.insert(
        matching.to_string(),
        json!({choice("options", "Force"): choice("choices", "Newton"), choice("options", "Energy"): choice("choices", "Watt"),
        choice("options", "Power"): choice("choices", "Joule")}),
    );
    answers.insert(blanks.to_string(), json!(["Capital", "Parigi"]));
    answers.insert(multi.to_string(), json!([k_(multi, "Electron"), k_(multi, "Muon")]));
    answers.insert(essay.to_string(), json!("Rayleigh scattering."));
    answers.insert(drawn.to_string(), json!(k_(drawn, "Wrong")));
    let mut bad = answers.clone();
    bad.insert(file.to_string(), json!(format!("/files/{theirs}")));
    assert!(field_error(t.try_act(&asha, "LmsQuizAttempt", aid, "save_answers", json!({"answers": bad})).await, "answers").contains("you uploaded"));
    answers.insert(file.to_string(), json!(format!("/files/{sheet}")));
    let done = t.act(&asha, "LmsQuizAttempt", aid, "submit_answers", json!({"answers": answers})).await;
    assert_eq!((done["status"].clone(), done["passed"].clone()), (json!("Awaiting Grading"), json!(false)), "not final while people grade");
    // 1 + 1 + 1 + ⅓ + 1 + ⅔ - ¼ of the drawn one, before the essay and the file.
    assert_eq!(dec(&done["score"]), n("4.75"));
    assert!(done["attempt"]["answers"].as_array().unwrap().iter().all(|r| r["correct_answer"].is_null()), "nothing revealed yet");

    // The queue, two graders who differ, a third who settles it; the learner reads nothing of it meanwhile.
    let queue = t.page(Some(&teacher), "teaching/grading").await;
    assert_eq!(queue["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(texts(&queue["attempts"][0]["questions"]), [essay.to_string(), file.to_string()].into_iter().collect());
    let grade = |who: &Ctx, v: Value| {
        let t = &t;
        let who = who.clone();
        async move { t.try_act(&who, "LmsQuizAttempt", aid, "grade_answers", v).await }
    };
    assert!(grade(&asha, json!({"question": essay.to_string(), "points": "4"})).await.is_err(), "not hers to grade");
    let first = grade(&tom, json!({"question": essay.to_string(), "rubric": {"Argument": "Strong", "Style": "Clear"}, "comment": "Tom's note"})).await.unwrap();
    assert_eq!(first["waiting_for"], json!("a second grader"));
    assert!(grade(&tom, json!({"question": essay.to_string(), "points": "1"})).await.is_err(), "a grader grades once");
    assert!(!Value::Object(t.k.get(&asha, "LmsQuizAttempt", aid, false).await.unwrap()).to_string().contains("Tom's note"), "not before it is final");
    assert!(grade(&teacher, json!({"question": essay.to_string(), "points": "9"})).await.is_err(), "within the question's points");
    let second = grade(&teacher, json!({"question": essay.to_string(), "rubric": {"Argument": "Weak", "Style": "Muddled"}})).await.unwrap();
    assert_eq!(second["waiting_for"], json!("a third grader to settle it"));
    grade(&manager, json!({"question": essay.to_string(), "rubric": {"Argument": "Strong", "Style": "Muddled"}, "comment": "Clear physics, untidy prose."}))
        .await
        .unwrap();
    let told = || t.count("select count(*) from message_send where tenant_id = $1 and user_id = $2 and template = $3", asha.user, "lms.grading_done");
    assert_eq!(told().await, 0, "not while an answer waits for its grade");
    grade(&teacher, json!({"question": file.to_string(), "points": "1.5", "comment": "Tables missing."})).await.unwrap();
    let last = grade(&tom, json!({"question": file.to_string(), "points": "1.5"})).await.unwrap();
    let a = &last["attempt"];
    assert_eq!(told().await, 1, "told once, when the last answer was graded");
    assert_eq!(t.notes(&asha, "Your result is ready: ").await, 1);
    // 4.75 + 2.8 (7 of 10 rubric points, out of 4) + 1.5 = 9.05 of 13.
    assert_eq!((a["status"].clone(), dec(&a["score"]), dec(&a["percentage"]), a["passed"].clone()), (json!("Submitted"), n("9.05"), n("69.62"), json!(true)));
    let essay_row = row(a, essay);
    assert_eq!((essay_row["comment"].clone(), dec(&essay_row["points_awarded"])), (json!("Clear physics, untidy prose."), n("2.8")));
    assert_eq!(essay_row["rubric_result"]["criteria"][1]["level"], json!("Muddled"));
    assert_eq!(row(a, file)["comment"], json!("Tables missing."), "the agreeing second grader keeps the first's comment");
    assert_eq!(row(a, numeric)["correct_answer"], json!({"answer": "9.81", "tolerance": "0.05"}), "revealed now");
    assert!(t.page(Some(&teacher), "teaching/grading").await["attempts"].as_array().unwrap().is_empty());
    let review = t.act(&teacher, "LmsQuizAttempt", aid, "review", json!({})).await;
    assert!(review["answers"].as_array().unwrap().iter().any(|r| r["question"] == json!(drawn.to_string())), "the review shows what was drawn");
    assert_eq!(t.count("select count(*) from lms_grading_note where tenant_id = $1 and attempt = $2 and $3 <> ''", aid, "x").await, 0);
    assert!(t.page(Some(&asha), "courses/physics").await["course"]["chapters"][0]["lessons"][0]["completed"] == json!(true), "the quiz lesson is done");

    // An assignment graded with its rubric: the score is the rubric's share of the maximum, and she sees the rubric.
    let sub = uid(&t.insert(&asha, "LmsAssignmentSubmission", json!({"assignment": assignment.to_string(), "answer": "My report"})).await);
    assert!(t.try_act(&teacher, "LmsAssignmentSubmission", sub, "grade", json!({"rubric": {"Argument": "Strong"}})).await.is_err(), "every criterion");
    let graded = t.act(&teacher, "LmsAssignmentSubmission", sub, "grade", json!({"rubric": "{\"Argument\": \"Strong\", \"Style\": \"Clear\"}"})).await;
    assert_eq!(dec(&graded["submission"]["score"]), n("20"));
    let page = t.page(Some(&asha), &format!("lessons/{}", lessons[1])).await;
    assert_eq!(page["assignment"]["submissions"][0]["rubric"]["criteria"][0]["level"], json!("Strong"));
}

// ───────────────────────────── the gradebook ─────────────────────────────

#[test]
fn gradebook_weights_drops_penalties_and_the_minimum_total() {
    run(gradebook());
}

/// Weighted categories with the lowest dropped, a late penalty, a hidden item, an excused one and an
/// override; learners see their own released marks only; the export; a course that needs 60% to
/// complete waits for the marks.
async fn gradebook() {
    let t = boot("grades", vec![], &[], |_| {}).await;
    let teacher = t.user("teacher@grades.test", "Tara Teacher", "Instructor").await;
    let asha = t.user("asha@grades.test", "Asha Rao", "Learner").await;
    let ben = t.user("ben@grades.test", "Ben Okafor", "Learner").await;
    let scale = uid(&t.insert(&t.admin, "LmsGradingScale", json!({"scale_name": "Letters", "bands": [{"grade": "A", "min_percent": "90"}, {"grade": "B", "min_percent": "75"}, {"grade": "C", "min_percent": "0"}]})).await);
    let course = uid(&t
        .insert(
            &teacher,
            "LmsCourse",
            json!({"title": "Biology", "instructors": [{"instructor": "teacher@grades.test"}],
        "grade_categories": [{"category": "Quizzes", "weight": "40", "drop_lowest": 1}, {"category": "Work", "weight": "60"}],
        "grading_scale": scale.to_string(), "min_grade_percent": "60"}),
        )
        .await);
    let c = course.to_string();
    let question = uid(&t
        .insert(&teacher, "LmsQuestion", json!({"question": "Cells?", "course": c, "options": [{"option": "Yes", "is_correct": true}, {"option": "No"}]}))
        .await);
    let quiz = uid(&t
        .insert(&teacher, "LmsQuiz", json!({"title": "Cells", "course": c, "passing_percentage": "50", "questions": [{"question": question.to_string()}]}))
        .await);
    let due = t.admin.today() - chrono::Duration::days(2);
    let assignment = uid(&t.insert(&teacher, "LmsAssignment", json!({"title": "Essay", "course": c, "max_score": "100", "due_date": due.to_string()})).await);
    let (_, lessons) = t
        .chapter(
            &teacher,
            course,
            "All",
            &[
                json!({"title": "Read"}),
                json!({"title": "Quiz", "lesson_type": "Quiz", "quiz": quiz.to_string()}),
                json!({"title": "Essay", "lesson_type": "Assignment", "assignment": assignment.to_string()}),
            ],
        )
        .await;
    t.update(&teacher, "LmsCourse", course, json!({"status": "Published"})).await;
    let item = |v: Value| {
        let mut v = v;
        v["course"] = json!(c);
        v
    };
    assert!(field_error(t.try_insert(&teacher, "LmsGradeItem", item(json!({"title": "Loose", "max_points": "10"}))).await, "category").contains("Quizzes"));
    t.insert(
        &teacher,
        "LmsGradeItem",
        item(json!({"title": "Cells quiz", "category": "Quizzes", "source": "Quiz", "quiz": quiz.to_string(), "max_points": "10"})),
    )
    .await;
    let lab1 = uid(&t.insert(&teacher, "LmsGradeItem", item(json!({"title": "Lab 1", "category": "Quizzes", "max_points": "10"}))).await);
    let lab2 = uid(&t.insert(&teacher, "LmsGradeItem", item(json!({"title": "Lab 2", "category": "Quizzes", "max_points": "10", "released": false}))).await);
    t.insert(
        &teacher,
        "LmsGradeItem",
        item(json!({"title": "Essay", "category": "Work", "source": "Assignment", "assignment": assignment.to_string(),
        "max_points": "100", "late_penalty_percent": "10", "late_penalty_max": "50"})),
    )
    .await;
    let ids = enrol(&t, &teacher, course, &["asha@grades.test", "ben@grades.test"]).await;
    let (ae, be) = (ids["asha@grades.test"], ids["ben@grades.test"]);
    let entry = |e: Uuid, it: Uuid, v: Value| {
        let mut v = v;
        v["enrollment"] = json!(e.to_string());
        v["item"] = json!(it.to_string());
        v
    };

    // Asha: the quiz right (10 of 10), labs 4 and 8 (the second hidden), the essay 90 but two days late (20% off: 72).
    t.act(&asha, "LmsEnrollment", ae, "complete_lesson", json!({"lesson": lessons[0].to_string()})).await;
    let a = t.act(&asha, "LmsEnrollment", ae, "start_quiz", json!({"quiz": quiz.to_string()})).await["attempt"].clone();
    t.act(&asha, "LmsQuizAttempt", vid(&a["id"]), "submit_answers", json!({"answers": {question.to_string(): key(&a, question, "Yes")}})).await;
    t.insert(&teacher, "LmsGradeEntry", entry(ae, lab1, json!({"points": "4"}))).await;
    t.insert(&teacher, "LmsGradeEntry", entry(ae, lab2, json!({"points": "8"}))).await;
    assert!(t.try_insert(&teacher, "LmsGradeEntry", entry(ae, lab2, json!({"points": "11"}))).await.is_err(), "once, and within its points");
    let sub = uid(&t.insert(&asha, "LmsAssignmentSubmission", json!({"assignment": assignment.to_string(), "answer": "Mitosis"})).await);
    assert_eq!(t.get("LmsEnrollment", ae).await["status"], json!("Active"), "nothing graded at Work yet");
    t.act(&teacher, "LmsAssignmentSubmission", sub, "grade", json!({"score": "90"})).await;

    let book = t.page(Some(&teacher), &format!("teaching/courses/{course}/gradebook")).await;
    let row_of = |b: &Value, who: &str| b["learners"].as_array().unwrap().iter().find(|l| l["learner"] == json!(who)).cloned().unwrap();
    let asha_row = row_of(&book, "asha@grades.test");
    // Quizzes: 10, 4, 8 with the lowest dropped = 18 of 20 = 90%; Work 72%; 0.4·90 + 0.6·72 = 79.2.
    assert_eq!((dec(&asha_row["total_percent"]), asha_row["grade"].clone()), (n("79.2"), json!("B")));
    assert_eq!((asha_row["marks"][3]["late_days"].clone(), dec(&asha_row["marks"][3]["points"])), (json!(2), n("72")));
    assert_eq!(t.get("LmsEnrollment", ae).await["status"], json!("Completed"), "every lesson done and 79.2% ≥ 60%");
    let mine = t.page(Some(&asha), "courses/biology/grades").await;
    assert_eq!(mine["items"].as_array().unwrap().len(), 3, "the hidden lab is not hers to see");
    assert_eq!(mine["learners"].as_array().unwrap().len(), 1);
    // Quizzes she sees: 10 and 4, the lowest dropped = 100%; 0.4·100 + 0.6·72 = 83.2.
    assert_eq!(dec(&mine["learners"][0]["total_percent"]), n("83.2"));
    assert!(t.call(Some(&asha), "GET", &format!("teaching/courses/{course}/gradebook")).await.is_err(), "not the book");
    assert!(t.list(&asha, "LmsGradeEntry", json!({})).await.is_err(), "nor the entries");

    // Ben: every lesson done by his instructor, but 2 of 10 in a lab is 20%: he waits until his marks reach 60%.
    for l in &lessons {
        t.act(&teacher, "LmsEnrollment", be, "complete_lesson", json!({"lesson": l.to_string()})).await;
    }
    let low = uid(&t.insert(&teacher, "LmsGradeEntry", entry(be, lab1, json!({"points": "2"}))).await);
    t.insert(&teacher, "LmsGradeEntry", entry(be, lab2, json!({"excused": true}))).await;
    let ben_row = row_of(&t.page(Some(&teacher), &format!("teaching/courses/{course}/gradebook")).await, "ben@grades.test");
    assert_eq!((dec(&ben_row["total_percent"]), ben_row["marks"][2]["excused"].clone()), (n("20"), json!(true)));
    assert_eq!(t.get("LmsEnrollment", be).await["status"], json!("Active"), "below the minimum total");
    ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("upkeep");
    assert_eq!(t.get("LmsEnrollment", be).await["status"], json!("Active"));
    t.update(&teacher, "LmsGradeEntry", low, json!({"points": "9"})).await;
    assert_eq!(t.get("LmsEnrollment", be).await["status"], json!("Completed"), "90% now");
    assert_eq!(t.page(Some(&ben), "courses/biology/grades").await["learners"][0]["learner"], json!("ben@grades.test"), "his own");

    // The export.
    let r = t.call(Some(&teacher), "GET", &format!("teaching/courses/{course}/gradebook?format=csv")).await.expect("csv");
    let text = String::from_utf8(r.body).unwrap();
    assert!(r.content_type.starts_with("text/csv"));
    assert!(text.starts_with("Learner,Email,Cells quiz,Lab 1,Lab 2,Essay,Total (%),Grade\n"), "{text}");
    assert!(text.contains("Asha Rao,asha@grades.test,10,4,8,72,79.2,B"), "{text}");
}

// ───────────────────────────── discussions ─────────────────────────────

#[test]
fn course_and_lesson_discussions() {
    run(discussions());
}

/// Threads and replies by the course's learners and instructors only; followers told of replies by
/// the package's template; answers marked, threads pinned and closed, a post reported to the
/// instructors and removed, kept with why, out of learners' sight.
async fn discussions() {
    let t = boot("talk", vec![], &[], |_| {}).await;
    let teacher = t.user("teacher@talk.test", "Tara Teacher", "Instructor").await;
    let asha = t.user("asha@talk.test", "Asha Rao", "Learner").await;
    let ben = t.user("ben@talk.test", "Ben Okafor", "Learner").await;
    let cy = t.user("cy@talk.test", "Cy Away", "Learner").await;
    let (course, lessons) = course_of(&t, &teacher, "Chemistry", 2, json!({})).await;
    enrol(&t, &teacher, course, &["asha@talk.test", "ben@talk.test"]).await;
    let say = |who: &Ctx, v: Value| {
        let t = &t;
        let who = who.clone();
        async move { t.try_act(&who, "LmsCourse", course, "discuss", v).await }
    };
    assert!(matches!(say(&cy, json!({"title": "Hi", "body": "Anyone?"})).await, Err(Error::Forbidden(_))), "not in the course");
    assert!(t.try_insert(&asha, "LmsPost", json!({"course": course.to_string(), "body": "direct"})).await.is_err(), "only through the course");
    let thread = vid(&say(&asha, json!({"title": "Moles?", "body": "What is a mole?"})).await.unwrap()["post"]["id"]);
    let lesson_thread = vid(&say(&ben, json!({"title": "Lesson 2", "body": "Typo here", "lesson": lessons[1].to_string()})).await.unwrap()["post"]["id"]);
    let reply = vid(&say(&ben, json!({"thread": thread.to_string(), "body": "6.022e23 things."})).await.unwrap()["post"]["id"]);
    assert!(
        t.count("select count(*) from message_send where tenant_id = $1 and record_id = $2 and template = $3", reply, "lms.discussion_reply").await > 0,
        "Asha follows her thread"
    );
    assert_eq!(
        t.count("select count(*) from message_send where tenant_id = $1 and user_id = $2 and template = $3", ben.user, "lms.discussion_reply").await,
        0,
        "not to its writer"
    );
    let answer = vid(&say(&teacher, json!({"thread": thread.to_string(), "body": "An amount of substance."})).await.unwrap()["post"]["id"]);
    assert!(
        t.count("select count(*) from message_send where tenant_id = $1 and user_id = $2 and template = $3", ben.user, "lms.discussion_reply").await > 0,
        "Ben follows once he replied"
    );

    // Moderation is the instructors'.
    assert!(t.try_act(&asha, "LmsPost", answer, "mark_answer", json!({})).await.is_err());
    t.act(&teacher, "LmsPost", answer, "mark_answer", json!({})).await;
    t.act(&teacher, "LmsPost", thread, "pin", json!({})).await;
    let page = t.page(Some(&asha), "courses/chemistry/discussion").await;
    assert_eq!(page["threads"].as_array().unwrap().len(), 1, "the course's, not the lesson's");
    assert_eq!((page["threads"][0]["pinned"].clone(), page["threads"][0]["replies"].clone()), (json!(true), json!(2)));
    assert_eq!(t.page(Some(&asha), &format!("courses/chemistry/discussion?lesson={}", lessons[1])).await["threads"][0]["id"], json!(lesson_thread.to_string()));
    let one = t.page(Some(&asha), &format!("courses/chemistry/discussion?thread={thread}")).await;
    assert_eq!((one["replies"][1]["answer"].clone(), one["following"].clone()), (json!(true), json!(true)));
    assert!(t.call(Some(&cy), "GET", "courses/chemistry/discussion").await.is_err(), "not hers to read");

    // Reported, then removed: kept with why, its text out of learners' sight.
    t.act(&asha, "LmsCourse", course, "report_post", json!({"post": reply.to_string(), "reason": "Off topic"})).await;
    assert!(t.count("select count(*) from message_send where tenant_id = $1 and user_id = $2 and template = $3", teacher.user, "lms.post_reported").await > 0);
    t.act(&teacher, "LmsPost", reply, "remove", json!({"reason": "Off topic"})).await;
    let one = t.page(Some(&asha), &format!("courses/chemistry/discussion?thread={thread}")).await;
    assert_eq!((one["replies"][0]["removed"].clone(), one["replies"][0]["body"].clone()), (json!(true), Value::Null));
    let kept = t.get("LmsPost", reply).await;
    assert_eq!((kept["body"].clone(), kept["removed_by"].clone()), (json!("6.022e23 things."), json!("teacher@talk.test")));
    assert_eq!(t.page(Some(&teacher), &format!("courses/chemistry/discussion?thread={thread}")).await["replies"][0]["body"], json!("6.022e23 things."));

    // Closed: no more replies; following can stop.
    t.act(&teacher, "LmsPost", thread, "close", json!({})).await;
    assert!(say(&ben, json!({"thread": thread.to_string(), "body": "late"})).await.is_err());
    t.act(&asha, "LmsCourse", course, "follow", json!({"thread": thread.to_string(), "follow": false})).await;
    assert_eq!(t.page(Some(&asha), &format!("courses/chemistry/discussion?thread={thread}")).await["following"], json!(false));
}

// ───────────────────────────── erasure ─────────────────────────────

#[test]
fn erasing_a_learner_reaches_the_discussions() {
    run(forgotten());
}

/// A learner who wrote, followed and reported in discussions is erased: their address is in no table of the app.
async fn forgotten() {
    let t = boot("forget", vec![], &[], |_| {}).await;
    let teacher = t.user("teacher@forget.test", "Tara Teacher", "Instructor").await;
    let asha = t.user("asha@forget.test", "Asha Rao", "Learner").await;
    let ben = t.user("ben@forget.test", "Ben Okafor", "Learner").await;
    let (course, _) = course_of(&t, &teacher, "Chemistry", 1, json!({})).await;
    enrol(&t, &teacher, course, &["asha@forget.test", "ben@forget.test"]).await;
    let say = |who: &Ctx, v: Value| {
        let t = &t;
        let who = who.clone();
        async move { t.try_act(&who, "LmsCourse", course, "discuss", v).await.unwrap() }
    };
    let thread = vid(&say(&asha, json!({"title": "Moles?", "body": "What is a mole?"})).await["post"]["id"]);
    let reply = vid(&say(&ben, json!({"thread": thread.to_string(), "body": "6.022e23 things."})).await["post"]["id"]);
    let own = vid(&say(&ben, json!({"title": "Ben's question", "body": "Why?"})).await["post"]["id"]);
    say(&asha, json!({"thread": own.to_string(), "body": "Because."})).await;
    // Ben's address is also on Asha's thread as a follower, and on her report of his reply.
    t.act(&asha, "LmsCourse", course, "report_post", json!({"post": reply.to_string(), "reason": "Off topic"})).await;
    t.act(&ben, "LmsCourse", course, "report_post", json!({"post": thread.to_string(), "reason": "Unclear"})).await;
    let found = |email: &'static str| {
        let t = &t;
        async move {
            let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
            let tables: Vec<String> = sqlx::query_scalar("select tablename::text from pg_tables where schemaname = 'public' and tablename like 'e\\_lms\\_%'")
                .fetch_all(&mut *tx)
                .await
                .unwrap();
            let mut hits = vec![];
            for table in tables {
                let n: i64 =
                    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("select count(*) from {table} x where tenant_id = $1 and x::text ilike '%{email}%'")))
                        .bind(t.tenant)
                        .fetch_one(&mut *tx)
                        .await
                        .unwrap();
                if n > 0 {
                    hits.push(format!("{table}: {n}"));
                }
            }
            hits
        }
    };
    let before = found("ben@forget.test").await;
    assert!(before.iter().any(|h| h.starts_with("e_lms_post")), "{before:?}");
    t.k.erase_personal_data(&t.admin, "ben@forget.test", "his request").await.expect("erasure");
    assert_eq!(found("ben@forget.test").await, Vec::<String>::new(), "no table of the app holds his address");
    assert!(!found("asha@forget.test").await.is_empty(), "hers stays");
    let _ = ben;
}

// ───────────────────────────── uploaded videos ─────────────────────────────

#[test]
fn uploaded_videos_play_to_enrolled_people_only() {
    run(own_video());
}

/// An uploaded video with captions, within the size Learn Settings allow, played by a link signed
/// for one enrolled person that expires; the seconds watched recorded, and the lesson completed at its
/// share (not by marking it done).
async fn own_video() {
    let t = boot("video", vec![], &[], |_| {}).await;
    t.k.set_file_store(Arc::new(MemFiles(Mutex::new(HashMap::new()))));
    let teacher = t.user("teacher@video.test", "Tara Teacher", "Instructor").await;
    let asha = t.user("asha@video.test", "Asha Rao", "Learner").await;
    let ben = t.user("ben@video.test", "Ben Okafor", "Learner").await;
    t.insert(&t.admin, "LmsSettings", json!({"video_max_mb": 1})).await;
    let (course, _) = course_of(&t, &teacher, "Optics", 1, json!({})).await;
    let chapter = uid(&t.list(&t.admin, "LmsChapter", json!({"course": course.to_string()})).await.unwrap()[0]);
    let store = |name: &'static str, ctype: &'static str, bytes: Vec<u8>| {
        let t = &t;
        let teacher = &teacher;
        async move { vid(&t.k.store_file(teacher, None, name, ctype, &bytes).await.expect("upload")["id"]) }
    };
    let big = store("big.mp4", "video/mp4", vec![0u8; 2 * 1024 * 1024]).await;
    let clip = store("clip.mp4", "video/mp4", b"\x00\x00\x00\x18ftypmp42 a tiny video".to_vec()).await;
    let vtt = store("en.vtt", "text/vtt", b"WEBVTT\n\n00:00.000 --> 00:01.000\nHello\n".to_vec()).await;
    let lesson = json!({"title": "Lenses", "chapter": chapter.to_string(), "lesson_type": "Video", "video_seconds": 100, "watch_percent": 80});
    let mut too_big = lesson.clone();
    too_big["video_file"] = json!(format!("/files/{big}"));
    assert!(field_error(t.try_insert(&teacher, "LmsLesson", too_big).await, "video_file").contains("at most 1 MB"));
    let mut wrong = lesson.clone();
    wrong["video_file"] = json!(format!("/files/{vtt}"));
    assert!(t.try_insert(&teacher, "LmsLesson", wrong).await.is_err(), "a video");
    let mut lesson = lesson;
    lesson["video_file"] = json!(format!("/files/{clip}"));
    lesson["captions_file"] = json!(format!("/files/{vtt}"));
    let lid = uid(&t.insert(&teacher, "LmsLesson", lesson).await);
    let enrolment = enrol(&t, &teacher, course, &["asha@video.test"]).await["asha@video.test"];

    let page = t.page(Some(&asha), &format!("lessons/{lid}")).await;
    let src = page["video"]["src"].as_str().unwrap().strip_prefix("/api/app/lms/").unwrap().to_string();
    let captions = page["video"]["captions"].as_str().unwrap().strip_prefix("/api/app/lms/").unwrap().to_string();
    let played = served(&t.k, t.tenant, t.call(Some(&asha), "GET", &src).await.expect("her link")).await;
    assert_eq!((played.status, played.content_type.as_str(), played.body.as_slice()), (200, "video/mp4", &b"\x00\x00\x00\x18ftypmp42 a tiny video"[..]));
    assert!(played.headers.iter().any(|(k, v)| k == "accept-ranges" && v == "bytes"));
    assert!(String::from_utf8(served(&t.k, t.tenant, t.call(Some(&asha), "GET", &captions).await.unwrap()).await.body).unwrap().starts_with("WEBVTT"));
    assert!(t.call(Some(&ben), "GET", &src).await.is_err(), "not enrolled");
    let tampered = src.replace("sig=", "sig=0");
    assert!(t.call(Some(&asha), "GET", &tampered).await.is_err(), "a link not signed as given");
    assert!(t.call(Some(&asha), "GET", &format!("lessons/{lid}/video")).await.is_err(), "no unsigned link");
    assert!(t.call(None, "GET", &format!("courses/optics/lessons/{lid}/file")).await.is_err(), "no public address");

    // Watching: not marked done; the page's word bounded by time; done at 80%.
    assert!(t.try_act(&asha, "LmsEnrollment", enrolment, "complete_lesson", json!({"lesson": lid.to_string()})).await.is_err());
    let w = t.act(&asha, "LmsEnrollment", enrolment, "video_progress", json!({"lesson": lid.to_string(), "seconds": 100})).await;
    assert_eq!((w["seconds_watched"].clone(), w["completed"].clone()), (json!(30), json!(false)), "a whole video at once is not believed");
    t.sql("update e_lms_package_progress set last_commit_at = now() - interval '2 minutes' where tenant_id = $1 and enrollment = $2", enrolment).await;
    let w = t.act(&asha, "LmsEnrollment", enrolment, "video_progress", json!({"lesson": lid.to_string(), "seconds": 85})).await;
    assert_eq!((w["seconds_watched"].clone(), w["completed"].clone()), (json!(85), json!(true)));
    assert_eq!(dec(&t.page(Some(&asha), &format!("lessons/{lid}")).await["video"]["percent_watched"]), n("85"));
    assert_eq!(
        t.count("select count(*) from e_lms_lesson_progress where tenant_id = $1 and enrollment = $2 and completed_via = $3", enrolment, "Video").await,
        1
    );
}

#[test]
fn addresses_from_the_platform() {
    let _db = DB.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(platform_addresses()).await.unwrap() });
}

/// With no public URL of Learn's, its addresses are the platform's, each from what calls it: a certificate's link, which
/// people follow, and the authorization endpoint, which the learner's browser comes to, through the operator's link host;
/// the issuer, keys and token endpoint a tool's server keeps and calls, at the hooks host. With Learn's own, as before.
async fn platform_addresses() {
    let url = std::env::var("FERRUM_LMS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_lms_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 8, ..Default::default() }).await.expect("connect");
    reset(&db).await;
    ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_lms::packages().expect("app packages").into_iter().filter(|p| !CONNECTORS.contains(&p.name())));
    packages.push(mail_double());
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    let lms_packages: Vec<String> = ferrum_app_lms::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
    hooks.app("lms", &lms_packages, ferrum_app_lms::register);
    hooks.own("lms", &lms_packages);
    let named = KernelSettings {
        public_url: Some("https://erp.learn.test".into()),
        link_host: Some("go.learn.test".into()),
        hooks_url: Some("https://hooks.learn.test".into()),
        ..Default::default()
    };
    let k = Kernel::boot(db, Catalog::from_packages(packages).expect("catalog"), hooks, named, None).await.expect("boot");
    k.set_file_store(Arc::new(MemFiles(Mutex::new(HashMap::new()))));
    let tenant = k
        .create_tenant(NewTenant {
            slug: "learn".into(),
            name: "Acme Academy".into(),
            admin_email: "admin@learn.test".into(),
            admin_password: PW.into(),
            admin_name: None,
            packages: vec!["lms".into()],
            settings: None,
        })
        .await
        .expect("tenant");
    let session = k.login("learn", "admin@learn.test", PW).await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let t = T { k: k.clone(), tenant, admin, site: k.hooks.site("lms").cloned().expect("site registered") };
    let manager = t.user("manager@learn.test", "Mona Manager", "LMS Manager").await;
    let teacher = t.user("teacher@learn.test", "Tara Teacher", "Instructor").await;
    let asha = t.user("asha@learn.test", "Asha Rao", "Learner").await;

    // A tool is given addresses by what calls them.
    let lab = json!({"tool_name": "Rust Lab", "login_url": "https://lab.test/login", "launch_url": "https://lab.test/launch"});
    let tool = t.insert(&manager, "LmsLtiTool", lab).await;
    assert_eq!(
        (tool["platform_issuer"].clone(), tool["platform_auth_url"].clone(), tool["platform_jwks_url"].clone(), tool["platform_token_url"].clone()),
        (
            json!("https://hooks.learn.test"),
            json!("https://go.learn.test/go/learn/p/api/app/lms/lti/auth"),
            json!("https://hooks.learn.test/api/site/learn/lms/lti/jwks"),
            json!("https://hooks.learn.test/api/site/learn/lms/lti/token")
        )
    );

    // A certificate's link goes through the link host.
    let course = uid(&t
        .insert(
            &teacher,
            "LmsCourse",
            json!({"title": "Rust Basics", "visibility": "Public", "issue_certificate": true, "instructors": [{"instructor": "teacher@learn.test"}]}),
        )
        .await);
    let chapter = uid(&t.insert(&teacher, "LmsChapter", json!({"course": course, "title": "Getting Started"})).await);
    let lesson = uid(&t.insert(&teacher, "LmsLesson", json!({"chapter": chapter, "title": "Welcome", "content": "What we will build."})).await);
    t.update(&teacher, "LmsCourse", course, json!({"status": "Published"})).await;
    let enrolment = uid(&t.insert(&asha, "LmsEnrollment", json!({"course": course})).await);
    t.act(&asha, "LmsEnrollment", enrolment, "complete_lesson", json!({"lesson": lesson})).await;
    let certificate = t.get("LmsCertificate", vid(&t.get("LmsEnrollment", enrolment).await["certificate"])).await;
    let code = certificate["verification_code"].as_str().unwrap();
    assert_eq!(certificate["verification_url"], json!(format!("https://go.learn.test/go/learn/p/api/site/learn/lms/certificates/{code}")));

    // With Learn's own address, as before.
    let own = json!({"public_url": "https://academy.example"});
    match t.list(&manager, "LmsSettings", json!({})).await.unwrap().first() {
        Some(settings) => drop(t.update(&manager, "LmsSettings", uid(settings), own).await),
        None => drop(t.insert(&manager, "LmsSettings", own).await),
    }
    let other = t
        .insert(&manager, "LmsLtiTool", json!({"tool_name": "Reader", "login_url": "https://reader.test/login", "launch_url": "https://reader.test/launch"}))
        .await;
    assert_eq!(
        (other["platform_issuer"].clone(), other["platform_auth_url"].clone()),
        (json!("https://academy.example"), json!("https://academy.example/api/app/lms/lti/auth"))
    );
}

/// What opens the test's vault: the database password of `url`, with Argon2id kept cheap for tests.
fn opener(url: &str) -> ferrum_kernel::vault::Opener {
    ferrum_kernel::vault::Opener {
        database_url: url.to_string(),
        file: "/nonexistent/root.key".into(),
        kdf: ferrum_kernel::vault::Kdf { m_kib: 64, t: 1, p: 1 },
        ..Default::default()
    }
}

// ───────────────────────────── lms-open-doors: public pages serve everyone, authoring needs staff ─────────────────────────────

#[test]
fn public_pages_serve_a_signed_in_customer_and_authoring_needs_staff() {
    run(open_doors());
}

/// A signed-in customer with no Learn role is served the public catalog, a public course, a free-preview lesson, the
/// categories and a certificate check exactly as anyone is (and an internal course is as missing as it is to anyone);
/// a person outside the workspace holding Learner or Online Learner opens no authoring view, not even of a course
/// that names their address as an instructor.
async fn open_doors() {
    let t = boot("doors", vec![], &[], |_| {}).await;
    let teacher = t.user("teacher@doors.test", "Tara Teacher", "Instructor").await;
    let bob = t.user("bob@doors.test", "Bob Member", "Learner").await;
    let (course, lessons) = course_of(&t, &teacher, "Open Rust", 2, json!({"visibility": "Public", "issue_certificate": true})).await;
    course_of(&t, &teacher, "Staff Rust", 1, json!({})).await;
    t.update(&teacher, "LmsLesson", lessons[0], json!({"is_preview": true})).await;
    let bobs = enrol(&t, &teacher, course, &["bob@doors.test"]).await["bob@doors.test"];
    finish(&t, &bob, bobs, &lessons).await;
    let cert = t.get("LmsCertificate", vid(&t.get("LmsEnrollment", bobs).await["certificate"])).await;
    let code = cert["verification_code"].as_str().unwrap().to_string();

    // A customer: signed in, outside the workspace, no Learn role.
    let id = t.k.create_user(&t.admin, "cy@elsewhere.test", "Cy Customer", Some(PW), &[], false).await.unwrap();
    let mut cy = t.k.load_ctx(t.tenant, id, None, "it".into()).await.unwrap();
    cy.outside = true;
    assert!(cy.roles.iter().all(|r| !matches!(r.as_str(), "Learner" | "Instructor" | "LMS Manager" | "Online Learner")));
    let public = ["courses", "courses/open-rust", "categories", &format!("courses/open-rust/lessons/{}", lessons[0]), &format!("certificates/{code}")];
    for path in public {
        assert_eq!(t.page(Some(&cy), path).await, t.page(None, path).await, "{path} reads the same to a customer as to anyone");
    }
    for path in ["courses/staff-rust", &format!("courses/open-rust/lessons/{}", lessons[1])] {
        assert!(matches!(err(t.call(Some(&cy), "GET", path).await), Error::NotFound(_)), "{path} is as missing to a customer as to anyone");
        assert!(matches!(err(t.call(None, "GET", path).await), Error::NotFound(_)));
    }
    assert!(t.call(Some(&cy), "GET", "dashboard").await.is_err(), "the signed-in pages still need a Learn role");
    assert!(t.call(Some(&cy), "GET", "teaching").await.is_err());
    // A member still reads a certificate's check.
    assert_eq!(t.page(Some(&bob), &format!("certificates/{code}")).await, t.page(None, &format!("certificates/{code}")).await);

    // Someone outside holding a Learn role, named as an instructor by address, authors nothing.
    let (mine, _) = course_of(&t, &teacher, "Ann's Rust", 1, json!({"visibility": "Public"})).await;
    let mut anns = vec![];
    for role in ["Learner", "Online Learner", "Instructor"] {
        let email = format!("ann-{}@elsewhere.test", role.to_lowercase().replace(' ', ""));
        let id = t.k.create_user(&t.admin, &email, "Ann Outside", Some(PW), &[role.into()], false).await.unwrap();
        let mut ann = t.k.load_ctx(t.tenant, id, None, "it".into()).await.unwrap();
        ann.outside = true;
        anns.push((role, email, ann));
    }
    let mut named = vec![json!({"instructor": "teacher@doors.test"})];
    named.extend(anns.iter().map(|(_, e, _)| json!({"instructor": e})));
    t.update(&teacher, "LmsCourse", mine, json!({"instructors": named})).await;
    for (role, _, ann) in &anns {
        for path in ["teaching".to_string(), "teaching/grading".into(), format!("teaching/courses/{mine}/gradebook"), format!("teaching/courses/{mine}/roster")]
        {
            assert!(matches!(err(t.call(Some(ann), "GET", &path).await), Error::Forbidden(_) | Error::NotFound(_)), "{role} outside opens {path}");
        }
    }
    // The course's own instructor and a manager still do.
    for who in [&teacher, &t.admin] {
        t.page(Some(who), &format!("teaching/courses/{mine}/roster")).await;
    }
}

// ───────────────────────────── lms-5: file answers, and grading through the gate ─────────────────────────────

#[test]
fn file_answers_belong_to_their_attempt() {
    run(file_answers());
}

/// A file a learner answers with is tied to the attempt, so the course's instructors read it as they read the
/// attempt; saving the same answer twice passes; another learner naming it in their own attempt is refused.
async fn file_answers() {
    let t = boot("fileans", vec![], &[], |_| {}).await;
    t.k.set_file_store(Arc::new(MemFiles(Mutex::new(HashMap::new()))));
    let teacher = t.user("teacher@fileans.test", "Tara Teacher", "Instructor").await;
    let asha = t.user("asha@fileans.test", "Asha Rao", "Learner").await;
    let ben = t.user("ben@fileans.test", "Ben Lee", "Learner").await;
    let course = uid(&t.insert(&teacher, "LmsCourse", json!({"title": "Lab", "instructors": [{"instructor": "teacher@fileans.test"}]})).await);
    let file_q = uid(&t
        .insert(&teacher, "LmsQuestion", json!({"question": "Upload your sheet", "question_type": "File Upload", "points": "2", "course": course.to_string()}))
        .await);
    let quiz =
        uid(&t.insert(&teacher, "LmsQuiz", json!({"title": "Lab quiz", "course": course.to_string(), "questions": [{"question": file_q.to_string()}]})).await);
    t.chapter(&teacher, course, "Lab", &[json!({"title": "Quiz", "lesson_type": "Quiz", "quiz": quiz.to_string()})]).await;
    t.update(&teacher, "LmsCourse", course, json!({"status": "Published"})).await;
    let enrolled = enrol(&t, &teacher, course, &["asha@fileans.test", "ben@fileans.test"]).await;
    let attempt_of = |who: &'static str| {
        let (t, e) = (&t, enrolled[who]);
        let q = quiz.to_string();
        let who = if who.starts_with("asha") { asha.clone() } else { ben.clone() };
        async move { vid(&t.act(&who, "LmsEnrollment", e, "start_quiz", json!({"quiz": q})).await["attempt"]["id"]) }
    };
    let (a, b) = (attempt_of("asha@fileans.test").await, attempt_of("ben@fileans.test").await);
    let sheet = vid(&t.k.store_file(&asha, None, "lab.pdf", "application/pdf", b"%PDF-1.4 lab").await.unwrap()["id"]);
    let mine = json!({"answers": {file_q.to_string(): format!("/files/{sheet}")}});
    t.act(&asha, "LmsQuizAttempt", a, "save_answers", mine.clone()).await;
    let tie = |sql: &'static str| {
        let t = &t;
        async move {
            let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
            sqlx::query_as::<_, (Option<String>, Option<Uuid>)>(sql).bind(t.tenant).bind(sheet).fetch_one(&mut *tx).await.unwrap()
        }
    };
    assert_eq!(
        tie("select entity, record_id from file_object where tenant_id = $1 and id = $2").await,
        (Some("LmsQuizAttempt".to_string()), Some(a)),
        "tied to her attempt"
    );
    t.act(&asha, "LmsQuizAttempt", a, "save_answers", mine).await;
    let stolen = json!({"answers": {file_q.to_string(): format!("/files/{sheet}")}});
    assert!(
        field_error(t.try_act(&ben, "LmsQuizAttempt", b, "save_answers", stolen).await, "answers").contains("you uploaded"),
        "another learner cannot use it"
    );
}

#[test]
fn grading_goes_through_the_gate_with_its_contract() {
    run(grading_gate());
}

/// The grading actions say what done means and declare the rubric; an essay is graded with its rubric's levels
/// through the gate, a repeat under the same key answers `repeated`, and a learner is refused.
async fn grading_gate() {
    use ferrum_kernel::capability::Invocation;
    let t = boot("gradegate", vec![], &[], |_| {}).await;
    let teacher = t.user("teacher@gradegate.test", "Tara Teacher", "Instructor").await;
    let asha = t.user("asha@gradegate.test", "Asha Rao", "Learner").await;
    let caps = t.k.catalog(&t.admin);
    for id in ["lms.lms_quiz_attempt.grade_answers", "lms.lms_assignment_submission.grade"] {
        let c = caps.iter().find(|c| c.id == id).unwrap_or_else(|| panic!("{id} in the catalog"));
        assert!(!c.completion.ends_with("is done, committed with this receipt"), "{id}: {}", c.completion);
    }
    let grade = caps.iter().find(|c| c.id == "lms.lms_quiz_attempt.grade_answers").unwrap();
    assert!(grade.input.to_string().contains("rubric"), "grade_answers declares rubric: {}", grade.input);

    let course = uid(&t.insert(&teacher, "LmsCourse", json!({"title": "Writing", "instructors": [{"instructor": "teacher@gradegate.test"}]})).await);
    let c = course.to_string();
    let rubric = uid(&t
        .insert(
            &teacher,
            "LmsRubric",
            json!({"title": "Essay", "course": c, "criteria": [{"criterion": "Argument"}], "levels": [{"criterion": "Argument", "level": "Good", "points": "5"}, {"criterion": "Argument", "level": "Weak", "points": "1"}]}),
        )
        .await);
    let essay = uid(&t
        .insert(&teacher, "LmsQuestion", json!({"question": "Argue", "question_type": "Essay", "points": "4", "course": c, "rubric": rubric.to_string()}))
        .await);
    let quiz = uid(&t.insert(&teacher, "LmsQuiz", json!({"title": "Essay quiz", "course": c, "questions": [{"question": essay.to_string()}]})).await);
    t.chapter(&teacher, course, "Main", &[json!({"title": "Quiz", "lesson_type": "Quiz", "quiz": quiz.to_string()})]).await;
    t.update(&teacher, "LmsCourse", course, json!({"status": "Published"})).await;
    let enrolment = enrol(&t, &teacher, course, &["asha@gradegate.test"]).await["asha@gradegate.test"];
    let started = t.act(&asha, "LmsEnrollment", enrolment, "start_quiz", json!({"quiz": quiz.to_string()})).await;
    let aid = vid(&started["attempt"]["id"]);
    t.act(&asha, "LmsQuizAttempt", aid, "submit_answers", json!({"answers": {essay.to_string(): "Because."}})).await;

    let ask = |who: &Ctx, key: &str| {
        let inv = Invocation::new(
            "lms.lms_quiz_attempt.grade_answers",
            json!({"id": aid, "params": {"question": essay.to_string(), "rubric": "{\"Argument\":\"Good\"}"}}),
        )
        .key(key);
        let (k, who) = (t.k.clone(), who.clone());
        async move { k.invoke(&who, inv).await }
    };
    assert!(ask(&asha, "g0").await.is_err(), "a learner is refused");
    let done = ask(&teacher, "g1").await.expect("graded through the gate");
    assert!(!done.repeated);
    assert_eq!(
        dec(&done.result["attempt"]["answers"].as_array().unwrap().iter().find(|r| r["question"] == json!(essay.to_string())).unwrap()["points_awarded"]),
        n("4"),
        "the rubric's points, scaled to the question"
    );
    let again = ask(&teacher, "g1").await.expect("a repeat");
    assert!(again.repeated, "the same key answers repeated");
}

// ───────────────────────────── lms-6: announcements ─────────────────────────────

#[test]
fn a_course_announcement_reaches_its_learners() {
    run(announcements());
}

async fn announcements() {
    use ferrum_kernel::capability::Invocation;
    let t = boot("notice", vec![], &[], |_| {}).await;
    let teacher = t.user("teacher@notice.test", "Tara Teacher", "Instructor").await;
    let other = t.user("other@notice.test", "Olga Other", "Instructor").await;
    let asha = t.user("asha@notice.test", "Asha Rao", "Learner").await;
    let ben = t.user("ben@notice.test", "Ben Lee", "Learner").await;
    let gone = t.user("gone@notice.test", "Gil Gone", "Learner").await;
    let late = t.user("late@notice.test", "Lea Late", "Learner").await;
    let stranger = t.user("stranger@notice.test", "Sam Stranger", "Learner").await;
    let (course, _) = course_of(&t, &teacher, "Optics", 1, json!({})).await;
    let enrolled = enrol(&t, &teacher, course, &["asha@notice.test", "ben@notice.test", "gone@notice.test"]).await;
    t.act(&gone, "LmsEnrollment", enrolled["gone@notice.test"], "withdraw", json!({})).await;

    // 1. Live learners are told, the withdrawn one is not.
    let told = t.act(&teacher, "LmsCourse", course, "announce", json!({"title": "Lab moved", "body": "The lab is on **Friday**."})).await;
    assert_eq!(told["told"], json!(2));
    drain(&t.k).await;
    for who in [&asha, &ben] {
        assert_eq!(t.notes(who, "Optics: Lab moved").await, 1, "{} is told once", who.email);
    }
    assert_eq!(t.notes(&gone, "Optics: Lab moved").await, 0, "withdrawn is not told");

    // 2. Through the gate once: the same key again is a repeat and keeps one record.
    let inv = |key: &str| Invocation::new("lms.lms_course.announce", json!({"id": course, "params": {"title": "Exam date", "body": "Next week."}})).key(key);
    assert!(!t.k.invoke(&teacher, inv("a1")).await.expect("announced").repeated);
    assert!(t.k.invoke(&teacher, inv("a1")).await.expect("repeat").repeated);
    assert_eq!(t.count("select count(*) from e_lms_announcement where tenant_id = $1 and course = $2 and title = $3", course, "Exam date").await, 1);

    // 3. Only the course's instructors announce.
    let ask = json!({"title": "Hi", "body": "x"});
    assert!(t.try_act(&asha, "LmsCourse", course, "announce", ask.clone()).await.is_err(), "a learner");
    assert!(t.try_act(&other, "LmsCourse", course, "announce", ask).await.is_err(), "another course's instructor");
    assert!(field_error(t.try_act(&teacher, "LmsCourse", course, "announce", json!({"title": "", "body": "x"})).await, "title").contains("required"));

    // 4. People in the course read it; others do not; a learner enrolled afterwards reads it too.
    let slug = "optics";
    let list = t.page(Some(&asha), &format!("courses/{slug}/announcements")).await;
    assert_eq!(list["announcements"].as_array().unwrap().len(), 2);
    assert_eq!(list["announcements"][0]["title"], json!("Exam date"), "newest first");
    assert!(t.call(Some(&stranger), "GET", &format!("courses/{slug}/announcements")).await.is_err());
    enrol(&t, &teacher, course, &["late@notice.test"]).await;
    assert_eq!(t.page(Some(&late), &format!("courses/{slug}/announcements")).await["announcements"].as_array().unwrap().len(), 2);

    // 5. Nobody writes the record directly.
    assert!(t.try_insert(&teacher, "LmsAnnouncement", json!({"course": course.to_string(), "title": "Forged", "body": "x"})).await.is_err());

    // 6. Erasing the author blanks their name and address.
    t.k.erase_personal_data(&t.admin, "teacher@notice.test", "her request").await.expect("erasure");
    assert_eq!(
        t.count(
            "select count(*) from e_lms_announcement x where x.tenant_id = $1 and x.course = $2 and x::text ilike '%' || $3 || '%'",
            course,
            "teacher@notice.test"
        )
        .await,
        0,
        "her address is gone"
    );
}

// ───────────────────────────── lms-7: learning paths ─────────────────────────────

/// A learner's enrolment in a course (the latest), if any.
async fn enrolment_in(t: &T, course: Uuid, email: &str) -> Option<Doc> {
    let mut rows = t.list(&t.admin, "LmsEnrollment", json!({"course": course.to_string(), "learner": email})).await.unwrap();
    rows.pop()
}

#[test]
fn learning_paths_in_order() {
    run(learning_paths());
}

async fn learning_paths() {
    let t = boot("paths", vec![], &[], |_| {}).await;
    let teacher = t.user("teacher@paths.test", "Tara Teacher", "Instructor").await;
    let ben = t.user("ben@paths.test", "Ben Lee", "Learner").await;
    let chen = t.user("chen@paths.test", "Chen Wu", "Learner").await;
    let dee = t.user("dee@paths.test", "Dee Dee", "Learner").await;
    let eli = t.user("eli@paths.test", "Eli Ray", "Learner").await;
    let (a, a_lessons) = course_of(&t, &teacher, "Step A", 1, json!({})).await;
    let (b, b_lessons) = course_of(&t, &teacher, "Step B", 1, json!({})).await;
    let (c, c_lessons) = course_of(&t, &teacher, "Step C", 1, json!({})).await;
    let path = uid(&t
        .insert(
            &teacher,
            "LmsLearningPath",
            json!({"title": "Track", "status": "Published", "ordered": true, "courses": [{"course": a}, {"course": b}, {"course": c}]}),
        )
        .await);

    // 1. In order: the first course only; the rest are locked.
    let joined = t.act(&ben, "LmsLearningPath", path, "join", json!({})).await;
    assert_eq!(joined["enrolled"].as_array().unwrap().len(), 1, "{joined}");
    assert_eq!(joined["enrolled"][0]["course_title"], json!("Step A"));
    assert_eq!(joined["locked"].as_array().unwrap().len(), 2);
    assert_eq!(joined["status"], json!("Active"));
    assert!(enrolment_in(&t, b, "ben@paths.test").await.is_none() && enrolment_in(&t, c, "ben@paths.test").await.is_none());

    // 6. Joining again is one record and answers the same; two joins at once make one too.
    let again = t.act(&ben, "LmsLearningPath", path, "join", json!({})).await;
    assert_eq!(again["progress"], joined["progress"]);
    assert_eq!((again["enrolled"].as_array().unwrap().len(), again["already_enrolled"].as_array().unwrap().len()), (0, 1));
    let join_chen = || {
        let (k, ctx) = (t.k.clone(), chen.clone());
        async move { k.run_action(&ctx, "LmsLearningPath", path, "join", json!({})).await }
    };
    let round = race(4, join_chen).await;
    assert!(round.iter().all(|r| r.is_ok()), "{round:?}");
    assert_eq!(t.count("select count(*) from e_lms_path_progress where tenant_id = $1 and path = $2 and $3 = $3", path, "").await, 2);
    assert_eq!(t.count("select count(*) from e_lms_enrollment where tenant_id = $1 and course = $2 and learner = $3", a, "chen@paths.test").await, 1);

    // The page shows each course and why one is locked.
    let page = t.page(Some(&ben), &format!("paths/{path}")).await;
    let states: Vec<_> = page["courses"].as_array().unwrap().iter().map(|c| c["state"].as_str().unwrap().to_string()).collect();
    assert_eq!(states, ["In progress", "Locked", "Locked"]);
    assert_eq!(page["courses"][1]["reason"], json!("complete Step A first"));
    assert_eq!(page["progress"]["status"], json!("Active"));
    assert!(t.page(Some(&dee), &format!("paths/{path}")).await["progress"].is_null());

    // 2. Completing a course opens the next in the same transaction; the path stays Active.
    let ea = uid(&enrolment_in(&t, a, "ben@paths.test").await.unwrap());
    finish(&t, &ben, ea, &a_lessons).await;
    let eb = enrolment_in(&t, b, "ben@paths.test").await.expect("the next course is open");
    assert!(enrolment_in(&t, c, "ben@paths.test").await.is_none());
    let progress = t.get("LmsPathProgress", vid(&joined["progress"])).await;
    assert_eq!(progress["status"], json!("Active"));
    assert_eq!(t.page(Some(&ben), &format!("paths/{path}")).await["courses"][0]["state"], json!("Completed"));

    // 3. The last course completes the path once, and the learner is told once.
    finish(&t, &ben, uid(&eb), &b_lessons).await;
    let ec = uid(&enrolment_in(&t, c, "ben@paths.test").await.unwrap());
    finish(&t, &ben, ec, &c_lessons).await;
    let progress = t.get("LmsPathProgress", vid(&joined["progress"])).await;
    assert_eq!(progress["status"], json!("Completed"));
    assert!(progress["completed_at"].is_string());
    drain(&t.k).await;
    assert_eq!(t.notes(&ben, "Path completed: Track").await, 1);
    ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("maintenance");
    drain(&t.k).await;
    assert_eq!(t.notes(&ben, "Path completed: Track").await, 1, "told once");
    assert_eq!(t.page(Some(&ben), &format!("paths/{path}")).await["progress"]["status"], json!("Completed"));

    // Nobody types the record in.
    assert!(t.try_insert(&teacher, "LmsPathProgress", json!({"path": path.to_string(), "learner": "dee@paths.test"})).await.is_err());
    assert!(t.try_insert(&t.admin, "LmsPathProgress", json!({"path": path.to_string(), "learner": "dee@paths.test"})).await.is_err());

    // 4. A path not in order enrols in everything, as before.
    let flat = uid(&t
        .insert(&teacher, "LmsLearningPath", json!({"title": "Flat", "status": "Published", "courses": [{"course": a}, {"course": b}, {"course": c}]}))
        .await);
    let joined = t.act(&dee, "LmsLearningPath", flat, "join", json!({})).await;
    assert_eq!(
        (joined["enrolled"].as_array().unwrap().len(), joined["locked"].as_array().unwrap().len(), joined["skipped"].as_array().unwrap().len()),
        (3, 0, 0)
    );

    // 5. A refused course is retried when it may be, and the rules are never jumped.
    let (x, x_lessons) = course_of(&t, &teacher, "Step X", 1, json!({})).await;
    let (d1, d1_lessons) = course_of(&t, &teacher, "Step D1", 1, json!({})).await;
    let (d2, _) = course_of(&t, &teacher, "Step D2", 1, json!({"prerequisites": [{"course": x}]})).await;
    let (d3, _) = course_of(&t, &teacher, "Step D3", 1, json!({"self_enrollment": false})).await;
    let strict = uid(&t
        .insert(
            &teacher,
            "LmsLearningPath",
            json!({"title": "Strict", "status": "Published", "ordered": true, "courses": [{"course": d1}, {"course": d2}, {"course": d3}]}),
        )
        .await);
    t.act(&eli, "LmsLearningPath", strict, "join", json!({})).await;
    finish(&t, &eli, uid(&enrolment_in(&t, d1, "eli@paths.test").await.unwrap()), &d1_lessons).await;
    assert!(enrolment_in(&t, d2, "eli@paths.test").await.is_none(), "the prerequisite is not met");
    let page = t.page(Some(&eli), &format!("paths/{strict}")).await;
    assert_eq!(page["courses"][1]["state"], json!("Locked"));
    assert!(page["courses"][1]["reason"].as_str().unwrap().contains("Step X"), "{page}");
    t.insert(&eli, "LmsEnrollment", json!({"course": x})).await;
    finish(&t, &eli, uid(&enrolment_in(&t, x, "eli@paths.test").await.unwrap()), &x_lessons).await;
    ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("maintenance");
    let e2 = enrolment_in(&t, d2, "eli@paths.test").await.expect("the upkeep enrols once the prerequisite is met");
    assert_eq!(t.page(Some(&eli), &format!("paths/{strict}")).await["courses"][2]["state"], json!("Locked"));
    // The third course is by invitation: finishing the second does not enrol the learner in it.
    finish(
        &t,
        &eli,
        uid(&e2),
        &[t.list(&t.admin, "LmsLesson", json!({"course": d2.to_string()})).await.unwrap().remove(0)["id"].as_str().unwrap().parse().unwrap()],
    )
    .await;
    ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("maintenance");
    assert!(enrolment_in(&t, d3, "eli@paths.test").await.is_none(), "a path never enrols past a course's own rules");
    let eli_progress = t.list(&t.admin, "LmsPathProgress", json!({"learner": "eli@paths.test"})).await.unwrap().remove(0);
    assert_eq!(eli_progress["status"], json!("Active"));

    // 7. The rules of self-enrolment did not move.
    let draft = uid(&t.insert(&teacher, "LmsCourse", json!({"title": "Draft one", "instructors": [{"instructor": teacher.email}]})).await);
    assert!(err(t.try_insert(&ben, "LmsEnrollment", json!({"course": draft})).await).to_string().contains("not open for enrolment"));
    assert!(err(t.try_insert(&ben, "LmsEnrollment", json!({"course": d3})).await).to_string().contains("by invitation"));
    assert!(field_error(t.try_insert(&ben, "LmsEnrollment", json!({"course": d2})).await, "course").contains("Step X"));

    // 8. People already on a path (before progress existed) get their record from the upkeep, as people who did not join.
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query("delete from e_lms_path_progress where tenant_id = $1 and path = $2 and learner = 'dee@paths.test'")
        .bind(t.tenant)
        .bind(flat)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let before = t.count("select count(*) from e_lms_path_progress where tenant_id = $1 and path = $2 and $3 = $3", flat, "").await;
    ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("maintenance");
    assert_eq!(t.count("select count(*) from e_lms_path_progress where tenant_id = $1 and path = $2 and $3 = $3", flat, "").await, before + 1);
    let made = t.list(&t.admin, "LmsPathProgress", json!({"path": flat.to_string(), "learner": "dee@paths.test"})).await.unwrap().remove(0);
    assert!(made["joined_at"].is_null() && made["status"] == json!("Active"), "{made:?}");

    // one_progress_per_path_and_learner: Ben has completed Step A; the test holds the lock of (path, Ben), his join waits
    // for it, the engine makes his progress row meanwhile, and the join then uses that row: one record, told once.
    let again = uid(&t.insert(&teacher, "LmsLearningPath", json!({"title": "Again", "status": "Published", "courses": [{"course": a}]})).await);
    let mut held = t.k.db.tenant_tx(t.tenant).await.unwrap();
    advisory(&mut held, &format!("lms:path:{}:{again}:ben@paths.test", t.tenant)).await;
    let joining = {
        let (k, ben) = (t.k.clone(), ben.clone());
        tokio::spawn(async move { k.run_action(&ben, "LmsLearningPath", again, "join", json!({})).await })
    };
    assert!(blocked(&t).await, "the join waits for the lock of the path and the learner");
    let engine = Ctx::system(t.tenant, t.k.registry.schema(t.tenant).await.unwrap());
    t.k.insert_tx(
        &engine,
        &mut held,
        "LmsPathProgress",
        obj(json!({"path": again.to_string(), "learner": "ben@paths.test", "learner_name": "Ben Lee", "status": "Active"})),
    )
    .await
    .expect("the engine makes the row meanwhile");
    held.commit().await.unwrap();
    joining.await.unwrap().expect("the join answers");
    assert_eq!(
        t.count("select count(*) from e_lms_path_progress where tenant_id = $1 and path = $2 and learner = $3", again, "ben@paths.test").await,
        1,
        "one progress per path and learner"
    );
    drain(&t.k).await;
    assert_eq!(t.notes(&ben, "Path completed: Again").await, 1, "told once");

    // 9. Erasing a learner reaches their progress.
    t.k.erase_personal_data(&t.admin, "ben@paths.test", "his request").await.expect("erasure");
    assert_eq!(
        t.count("select count(*) from e_lms_path_progress x where x.tenant_id = $1 and x.path = $2 and x::text ilike '%' || $3 || '%'", path, "ben@paths.test")
            .await,
        0
    );
}

// ───────────────────────────── lms-8: waitlists and venues ─────────────────────────────

/// A cohort of the course, running today, with its capacity and whether it keeps a waitlist.
async fn cohort_of(t: &T, who: &Ctx, course: Uuid, title: &str, capacity: i64, waitlist: bool, extra: Value) -> Uuid {
    let today = who.today();
    let mut c = json!({"course": course.to_string(), "title": title, "start_date": (today - chrono::Duration::days(7)).to_string(),
        "end_date": (today + chrono::Duration::days(90)).to_string(), "capacity": capacity, "waitlist": waitlist, "instructors": [{"instructor": who.email}]});
    c.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
    uid(&t.insert(who, "LmsCohort", c).await)
}

/// The learner's enrolment (admin's view) if there is one.
async fn member(t: &T, course: Uuid, email: &str) -> Option<Doc> {
    enrolment_in(t, course, email).await
}

#[test]
fn a_cohort_waitlist() {
    run(waitlists());
}

async fn waitlists() {
    use ferrum_kernel::capability::Invocation;
    let t = boot("waits", vec![], &[], |_| {}).await;
    let teacher = t.user("teacher@waits.test", "Tara Teacher", "Instructor").await;
    let manager = t.user("manager@waits.test", "Mona Manager", "LMS Manager").await;
    let mut who = HashMap::new();
    for n in ["a1", "a2", "a3", "a4", "a5", "a6"] {
        who.insert(n, t.user(&format!("{n}@waits.test"), n, "Learner").await);
    }
    let mail = |n: &str| format!("{n}@waits.test");
    let (course, _) = course_of(&t, &teacher, "Pottery", 1, json!({})).await;
    let slug = t.get("LmsCourse", course).await["slug"].as_str().unwrap().to_string();
    let k = cohort_of(&t, &teacher, course, "Spring", 1, true, json!({})).await;
    let join = |n: &'static str, course: Uuid, cohort: Uuid| {
        let (t, who) = (&t, who[n].clone());
        async move { t.try_act(&who, "LmsCourse", course, "join_waitlist", json!({"cohort": cohort.to_string()})).await }
    };

    // 1. A full cohort refuses as before and takes a waiting list; joining again keeps the place.
    t.insert(&who["a1"], "LmsEnrollment", json!({"course": course.to_string(), "cohort": k.to_string()})).await;
    assert!(
        matches!(err(t.try_insert(&who["a2"], "LmsEnrollment", json!({"course": course.to_string(), "cohort": k.to_string()})).await), Error::Conflict(m) if m.contains("full"))
    );
    let first = join("a2", course, k).await.expect("joined");
    assert_eq!(first["position"], json!(1));
    assert_eq!(join("a3", course, k).await.expect("joined")["position"], json!(2));
    let again = join("a2", course, k).await.expect("again");
    assert_eq!((again["position"].clone(), again["entry"].clone()), (json!(1), first["entry"].clone()));
    assert_eq!(t.count("select count(*) from e_lms_waitlist_entry where tenant_id = $1 and cohort = $2 and $3 = $3", k, "").await, 2);
    assert!(member(&t, course, &mail("a2")).await.is_none(), "waiting is not being enrolled");
    let page = t.page(Some(&who["a3"]), &format!("courses/{slug}")).await;
    assert_eq!((page["course"]["cohorts"][0]["waiting"].clone(), page["course"]["cohorts"][0]["my_waitlist"]["position"].clone()), (json!(2), json!(2)));

    // 2. A withdrawal enrols the first in line in the same transaction, once told; the next moves up.
    let e1 = uid(&member(&t, course, &mail("a1")).await.unwrap());
    t.act(&who["a1"], "LmsEnrollment", e1, "withdraw", json!({})).await;
    let e2 = member(&t, course, &mail("a2")).await.expect("the first in line is enrolled");
    assert_eq!((e2["status"].clone(), e2["cohort"].clone()), (json!("Active"), json!(k.to_string())));
    let entry = t.get("LmsWaitlistEntry", vid(&first["entry"])).await;
    assert_eq!((entry["status"].clone(), entry["enrollment"].clone()), (json!("Enrolled"), e2["id"].clone()));
    drain(&t.k).await;
    assert_eq!(t.notes(&who["a2"], "You have a place").await, 1);
    assert_eq!(t.notes(&who["a3"], "You have a place").await, 0);
    assert!(member(&t, course, &mail("a3")).await.is_none());
    let page = t.page(Some(&who["a3"]), &format!("courses/{slug}")).await;
    assert_eq!(page["course"]["cohorts"][0]["my_waitlist"]["position"], json!(1));

    // 6. A waitlist is one's own: others cannot read it; leaving answers true, then false; another course's cohort is refused.
    assert!(t.k.get(&who["a4"], "LmsWaitlistEntry", vid(&first["entry"]), false).await.is_err());
    assert!(t.list(&who["a4"], "LmsWaitlistEntry", json!({})).await.unwrap().is_empty());
    let (other, _) = course_of(&t, &teacher, "Glass", 1, json!({})).await;
    assert!(t.try_act(&who["a4"], "LmsCourse", other, "join_waitlist", json!({"cohort": k.to_string()})).await.is_err(), "the cohort is not that course's");
    assert!(t.try_insert(&who["a4"], "LmsWaitlistEntry", json!({"cohort": k.to_string(), "learner": mail("a4")})).await.is_err(), "nobody types an entry in");
    let leave = |n: &'static str| {
        let (t, who) = (&t, who[n].clone());
        async move { t.act(&who, "LmsCourse", course, "leave_waitlist", json!({"cohort": k.to_string()})).await }
    };
    assert_eq!(leave("a3").await["left"], json!(true));
    assert_eq!(leave("a3").await["left"], json!(false));

    // 3. A cohort without a waitlist refuses as before.
    let (plain_course, _) = course_of(&t, &teacher, "Plain", 1, json!({})).await;
    let plain = cohort_of(&t, &teacher, plain_course, "Plain", 1, false, json!({})).await;
    t.insert(&who["a1"], "LmsEnrollment", json!({"course": plain_course.to_string(), "cohort": plain.to_string()})).await;
    assert!(matches!(
        err(t.try_insert(&who["a4"], "LmsEnrollment", json!({"course": plain_course.to_string(), "cohort": plain.to_string()})).await),
        Error::Conflict(_)
    ));
    assert!(field_error(join("a4", plain_course, plain).await, "cohort").contains("no waitlist"));
    assert!(matches!(err(join("a4", plain_course, Uuid::now_v7()).await), Error::Validation(_)), "no such cohort");

    // 5. Nobody enrols past someone waiting; the upkeep serves the first in line when a manager frees a place.
    let (held_course, _) = course_of(&t, &teacher, "Held", 1, json!({})).await;
    let held = cohort_of(&t, &teacher, held_course, "Held", 1, true, json!({})).await;
    t.insert(&who["a4"], "LmsEnrollment", json!({"course": held_course.to_string(), "cohort": held.to_string()})).await;
    let waiting = join("a5", held_course, held).await.expect("waits");
    let e4 = uid(&member(&t, held_course, &mail("a4")).await.unwrap());
    t.k.delete(&manager, "LmsEnrollment", e4, None).await.expect("the manager removes an enrolment: no hook of Learn sees a place free");
    let past = err(t.try_insert(&who["a6"], "LmsEnrollment", json!({"course": held_course.to_string(), "cohort": held.to_string()})).await);
    assert!(matches!(&past, Error::Conflict(m) if m.contains("waiting")), "{past:?}");
    ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("maintenance");
    assert_eq!(t.get("LmsWaitlistEntry", vid(&waiting["entry"])).await["status"], json!("Enrolled"));
    assert_eq!(member(&t, held_course, &mail("a5")).await.unwrap()["cohort"], json!(held.to_string()));

    // 4. Places are never oversold: a withdrawal, a larger capacity and two direct enrolments at once.
    let (busy_course, _) = course_of(&t, &teacher, "Busy", 1, json!({})).await;
    let busy = cohort_of(&t, &teacher, busy_course, "Busy", 1, true, json!({})).await;
    t.insert(&who["a1"], "LmsEnrollment", json!({"course": busy_course.to_string(), "cohort": busy.to_string()})).await;
    for n in ["a2", "a3", "a4"] {
        join(n, busy_course, busy).await.unwrap_or_else(|e| panic!("{n} waits: {e:?}"));
    }
    let e1b = uid(&member(&t, busy_course, &mail("a1")).await.unwrap());
    let mut jobs = Vec::new();
    {
        let (k_, a1) = (t.k.clone(), who["a1"].clone());
        jobs.push(tokio::spawn(async move { k_.run_action(&a1, "LmsEnrollment", e1b, "withdraw", json!({})).await.map(|_| ()) }));
        let (k_, teacher_) = (t.k.clone(), teacher.clone());
        jobs.push(tokio::spawn(async move { k_.update(&teacher_, "LmsCohort", busy, obj(json!({"capacity": 3})), None).await.map(|_| ()) }));
        for n in ["a5", "a6"] {
            let (k_, teacher_, who_) = (t.k.clone(), teacher.clone(), mail(n));
            jobs.push(tokio::spawn(async move {
                k_.insert(&teacher_, "LmsEnrollment", obj(json!({"course": busy_course.to_string(), "learner": who_, "cohort": busy.to_string()})))
                    .await
                    .map(|_| ())
            }));
        }
    }
    for j in jobs {
        let _ = j.await.expect("task");
    }
    let (live, capacity) = (
        t.count("select count(*) from e_lms_enrollment where tenant_id = $1 and cohort = $2 and status <> 'Withdrawn' and $3 = $3", busy, "").await,
        t.get("LmsCohort", busy).await["capacity"].as_i64().unwrap(),
    );
    assert!(live <= capacity, "{live} live enrolments in a cohort of {capacity}");
    assert_eq!(
        t.count(
            "select count(*) from e_lms_waitlist_entry w where w.tenant_id = $1 and w.cohort = $2 and w.status = 'Enrolled' and $3 = $3 \
             and not exists (select 1 from e_lms_enrollment e where e.tenant_id = w.tenant_id and e.id = w.enrollment and e.cohort = w.cohort and e.status <> 'Withdrawn')",
            busy,
            ""
        )
        .await,
        0,
        "nobody is marked enrolled without a place"
    );

    // 7. The rules still apply when a place frees: someone who no longer meets a prerequisite is taken off with the reason.
    let (basics, basics_lessons) = course_of(&t, &teacher, "Clay Basics", 1, json!({})).await;
    let (adv, _) = course_of(&t, &teacher, "Clay Advanced", 1, json!({"prerequisites": [{"course": basics}]})).await;
    for n in ["a2", "a3"] {
        let e = enrol(&t, &teacher, basics, &[&mail(n)]).await;
        finish(&t, &who[n], e[&mail(n)], &basics_lessons).await;
    }
    let rules = cohort_of(&t, &teacher, adv, "Advanced spring", 1, true, json!({})).await;
    enrol(&t, &teacher, adv, &[&mail("a1")]).await;
    let e_a1 = uid(&member(&t, adv, &mail("a1")).await.unwrap());
    t.k.update(&teacher, "LmsEnrollment", e_a1, obj(json!({"cohort": rules.to_string()})), None).await.expect("a1 in the cohort");
    let wait = |n: &'static str| {
        let (t, who) = (&t, who[n].clone());
        async move { t.act(&who, "LmsCourse", adv, "join_waitlist", json!({"cohort": rules.to_string()})).await }
    };
    let w2 = wait("a2").await;
    wait("a3").await;
    let lapsed = uid(&member(&t, basics, &mail("a2")).await.unwrap());
    t.k.delete(&manager, "LmsEnrollment", lapsed, None).await.expect("a2's prerequisite is gone");
    t.act(&who["a1"], "LmsEnrollment", e_a1, "withdraw", json!({})).await;
    let off = t.get("LmsWaitlistEntry", vid(&w2["entry"])).await;
    assert_eq!(off["status"], json!("Left"));
    assert!(off["note"].as_str().unwrap().contains("Clay Basics"), "{off:?}");
    assert!(member(&t, adv, &mail("a2")).await.is_none());
    assert!(member(&t, adv, &mail("a3")).await.is_some_and(|e| e["status"] == json!("Active")), "the next in line is enrolled");

    // 10. Both actions go through the gate: the same key is a repeat.
    let (gated_course, _) = course_of(&t, &teacher, "Gated", 1, json!({})).await;
    let gated = cohort_of(&t, &teacher, gated_course, "Gated", 1, true, json!({})).await;
    t.insert(&who["a1"], "LmsEnrollment", json!({"course": gated_course.to_string(), "cohort": gated.to_string()})).await;
    let inv = |key: &str| Invocation::new("lms.lms_course.join_waitlist", json!({"id": gated_course, "params": {"cohort": gated.to_string()}})).key(key);
    assert!(!t.k.invoke(&who["a6"], inv("w1")).await.expect("joined").repeated);
    assert!(t.k.invoke(&who["a6"], inv("w1")).await.expect("repeat").repeated);
    assert_eq!(t.count("select count(*) from e_lms_waitlist_entry where tenant_id = $1 and cohort = $2 and $3 = $3", gated, "").await, 1);

    // promotion_waits_for_the_cohort_and_never_overfills: a cohort of one with its place freed and one person waiting; the
    // test holds the cohort's row, the upkeep's promotion waits for it, a manager fills the place meanwhile, and the
    // promotion then finds no place.
    let (one_course, _) = course_of(&t, &teacher, "Kiln", 1, json!({})).await;
    let one = cohort_of(&t, &teacher, one_course, "Kiln", 1, true, json!({})).await;
    t.insert(&who["a1"], "LmsEnrollment", json!({"course": one_course.to_string(), "cohort": one.to_string()})).await;
    let queued = t.act(&who["a2"], "LmsCourse", one_course, "join_waitlist", json!({"cohort": one.to_string()})).await;
    let freed = uid(&member(&t, one_course, &mail("a1")).await.unwrap());
    t.k.delete(&manager, "LmsEnrollment", freed, None).await.expect("the place is freed without a promotion");
    let mut held = t.k.db.tenant_tx(t.tenant).await.unwrap();
    sqlx::query("select 1 from e_lms_cohort where tenant_id = $1 and id = $2 for update").bind(t.tenant).bind(one).execute(&mut *held).await.unwrap();
    let upkeep = {
        let k = t.k.clone();
        let tenant = t.tenant;
        tokio::spawn(async move { ferrum_app_lms::maintenance(&k, tenant).await })
    };
    assert!(blocked(&t).await, "the promotion waits for the cohort");
    t.k.insert_tx(&manager, &mut held, "LmsEnrollment", obj(json!({"course": one_course.to_string(), "learner": mail("a3"), "cohort": one.to_string()})))
        .await
        .expect("the manager fills the place meanwhile");
    held.commit().await.unwrap();
    upkeep.await.unwrap().expect("maintenance");
    assert_eq!(
        t.count("select count(*) from e_lms_enrollment where tenant_id = $1 and cohort = $2 and status <> 'Withdrawn' and $3 = $3", one, "").await,
        1,
        "a cohort of one holds one"
    );
    assert_eq!(t.get("LmsWaitlistEntry", vid(&queued["entry"])).await["status"], json!("Waiting"), "the person waiting still waits");

    // 11. Erasing a learner reaches the waitlist.
    t.k.erase_personal_data(&t.admin, &mail("a6"), "her request").await.expect("erasure");
    assert_eq!(
        t.count(
            "select count(*) from e_lms_waitlist_entry x where x.tenant_id = $1 and x.cohort = $2 and x::text ilike '%' || $3 || '%'",
            gated,
            "a6@waits.test"
        )
        .await,
        0
    );
}

#[test]
fn venues_are_not_double_booked() {
    run(venues());
}

async fn venues() {
    let t = boot("rooms", vec![], &[], |_| {}).await;
    let teacher = t.user("teacher@rooms.test", "Tara Teacher", "Instructor").await;
    let (course, _) = course_of(&t, &teacher, "Welding", 1, json!({})).await;
    let hall = uid(&t.insert(&teacher, "LmsVenue", json!({"venue_name": "Hall", "room": "A1", "address": "1 Main St", "seats": 10})).await);
    let session = |at: &str, minutes: i64| json!({"title": "Class", "starts_at": at, "duration_minutes": minutes, "venue": hall.to_string()});
    let first = cohort_of(&t, &teacher, course, "Mornings", 5, false, json!({"sessions": [session("2037-05-01T10:00:00Z", 60)]})).await;

    // 8. Two cohorts cannot overlap in one venue, and the clash names the other.
    let clash = t
        .try_insert(
            &teacher,
            "LmsCohort",
            json!({"course": course.to_string(), "title": "Clash", "start_date": "2037-04-01", "end_date": "2037-06-01", "capacity": 5,
        "sessions": [session("2037-05-01T10:30:00Z", 60)]}),
        )
        .await;
    assert!(field_error(clash, "venue").contains("Mornings"));
    // The next hour is free, and so is the venue for a session of the same cohort only once.
    let next = t
        .try_insert(
            &teacher,
            "LmsCohort",
            json!({"course": course.to_string(), "title": "Next", "start_date": "2037-04-01", "end_date": "2037-06-01", "capacity": 5,
        "sessions": [session("2037-05-01T11:00:00Z", 60)]}),
        )
        .await;
    assert!(next.is_ok(), "{next:?}");
    let twice =
        t.try_update(&teacher, "LmsCohort", first, json!({"sessions": [session("2037-05-01T10:00:00Z", 60), session("2037-05-01T10:30:00Z", 60)]})).await;
    assert!(field_error(twice, "venue").contains("this cohort"));
    // Two saves at once for the same hour: exactly one succeeds.
    let race_at = |title: &'static str| {
        let (k, teacher, hall) = (t.k.clone(), teacher.clone(), hall);
        async move {
            k.insert(
                &teacher,
                "LmsCohort",
                obj(json!({"course": course.to_string(), "title": title, "start_date": "2037-04-01", "end_date": "2037-09-01", "capacity": 5,
                    "sessions": [{"title": "Class", "starts_at": "2037-08-01T10:00:00Z", "duration_minutes": 60, "venue": hall.to_string()}]})),
            )
            .await
        }
    };
    let (x, y) = tokio::join!(tokio::spawn(race_at("Race one")), tokio::spawn(race_at("Race two")));
    let outcomes = [x.unwrap().is_ok(), y.unwrap().is_ok()];
    assert_eq!(outcomes.iter().filter(|o| **o).count(), 1, "{outcomes:?}");

    // venue_lock_makes_the_second_booking_see_the_first: the test holds the venue's advisory lock, a second cohort's save
    // waits for it, the first cohort books the hour meanwhile, and the waiting save then sees that booking.
    let mut held = t.k.db.tenant_tx(t.tenant).await.unwrap();
    advisory(&mut held, &format!("lms:venue:{}:{hall}", t.tenant)).await;
    let late = {
        let (k, teacher) = (t.k.clone(), teacher.clone());
        tokio::spawn(async move {
            k.insert(
                &teacher,
                "LmsCohort",
                obj(json!({"course": course.to_string(), "title": "Late B", "start_date": "2037-09-01", "end_date": "2037-11-01", "capacity": 5,
                    "sessions": [{"title": "Class", "starts_at": "2037-10-01T10:00:00Z", "duration_minutes": 60, "venue": hall.to_string()}]})),
            )
            .await
        })
    };
    assert!(blocked(&t).await, "the save waits for the venue");
    t.k.update_tx(
        &teacher,
        &mut held,
        "LmsCohort",
        first,
        obj(json!({"sessions": [session("2037-05-01T10:00:00Z", 60), session("2037-10-01T10:00:00Z", 60)]})),
        None,
    )
    .await
    .expect("the first cohort books the hour while the other save waits");
    held.commit().await.unwrap();
    assert!(field_error(late.await.unwrap(), "venue").contains("Mornings"), "the waiting save sees the booking made meanwhile");

    // 9. A cohort fits its room.
    let big = t
        .try_insert(
            &teacher,
            "LmsCohort",
            json!({"course": course.to_string(), "title": "Big", "start_date": "2037-04-01", "end_date": "2037-06-01", "capacity": 11,
        "sessions": [session("2037-05-02T10:00:00Z", 60)]}),
        )
        .await;
    assert!(field_error(big, "capacity").contains("10 seats"));
    let unlimited = t
        .try_insert(
            &teacher,
            "LmsCohort",
            json!({"course": course.to_string(), "title": "Open", "start_date": "2037-04-01", "end_date": "2037-06-01",
        "sessions": [session("2037-05-02T10:00:00Z", 60)]}),
        )
        .await;
    assert!(field_error(unlimited, "capacity").contains("10 seats"));

    // Where a session is, for people in the cohort.
    let asha = t.user("asha@rooms.test", "Asha Rao", "Learner").await;
    let e = enrol(&t, &teacher, course, &["asha@rooms.test"]).await;
    t.update(&teacher, "LmsEnrollment", e["asha@rooms.test"], json!({"cohort": first.to_string()})).await;
    let mine = t.page(Some(&asha), "dashboard").await;
    assert_eq!(mine["upcoming_sessions"][0]["venue"]["name"], json!("Hall"), "{mine}");
    assert_eq!(mine["upcoming_sessions"][0]["venue"]["room"], json!("A1"));
}

// ───────────────────────────── lms-10: peer review of assignments ─────────────────────────────

#[test]
fn peer_review_of_assignments() {
    run(peers());
}

async fn peers() {
    use ferrum_kernel::capability::Invocation;
    let t = boot("peers", vec![], &[], |_| {}).await;
    t.k.set_file_store(Arc::new(MemFiles(Mutex::new(HashMap::new()))));
    let teacher = t.user("teacher@peers.test", "Tara Teacher", "Instructor").await;
    let mut who = Vec::new();
    for n in 1..=6 {
        who.push(t.user(&format!("l{n}@peers.test"), &format!("Learner {n}"), "Learner").await);
    }
    let mail = |n: usize| format!("l{n}@peers.test");
    let (course, _) = course_of(&t, &teacher, "Writing", 1, json!({})).await;
    let rubric = uid(&t
        .insert(
            &teacher,
            "LmsRubric",
            json!({"title": "Essay", "course": course.to_string(), "criteria": [{"criterion": "Argument"}, {"criterion": "Style"}],
                "levels": [{"criterion": "Argument", "level": "Strong", "points": "6"}, {"criterion": "Argument", "level": "Weak", "points": "2"},
                           {"criterion": "Style", "level": "Clear", "points": "4"}, {"criterion": "Style", "level": "Muddled", "points": "1"}]}),
        )
        .await);
    let work = uid(&t
        .insert(&teacher, "LmsAssignment", json!({"title": "Essay", "course": course.to_string(), "peer_reviews": 2, "rubric": rubric.to_string()}))
        .await);
    let (_, lessons) = t.chapter(&teacher, course, "Work", &[json!({"title": "Essay", "lesson_type": "Assignment", "assignment": work.to_string()})]).await;
    let all: Vec<String> = (1..=5).map(mail).collect();
    enrol(&t, &teacher, course, &all.iter().map(String::as_str).collect::<Vec<_>>()).await;
    // Four hand in, the first with a file.
    let pdf = t.k.store_file(&who[0], None, "essay.pdf", "application/pdf", b"%PDF-1.4 essay of one").await.unwrap();
    let mut subs = HashMap::new();
    for n in 1..=4 {
        let mut v = json!({"assignment": work.to_string(), "answer": format!("Essay of {n}")});
        if n == 1 {
            v["attachment"] = pdf["url"].clone();
        }
        subs.insert(mail(n), uid(&t.insert(&who[n - 1], "LmsAssignmentSubmission", v).await));
    }
    let reviews = || async { t.list(&t.admin, "LmsPeerReview", json!({"assignment": work.to_string()})).await.unwrap() };

    // 1 and 2. Spread evenly, never to the author.
    let ran = t.act(&teacher, "LmsAssignment", work, "assign_reviews", json!({})).await;
    assert_eq!((ran["assigned"].clone(), ran["submissions"].clone(), ran["short"].clone()), (json!(8), json!(4), json!(0)), "{ran}");
    let list = reviews().await;
    let by_submission = |sub: Uuid| list.iter().filter(|r| r["submission"] == json!(sub.to_string())).count();
    let mut todo: HashMap<String, usize> = HashMap::new();
    for r in &list {
        let own = subs.iter().find(|(_, s)| r["submission"] == json!(s.to_string())).unwrap().0.clone();
        assert_ne!(r["reviewer"].as_str().unwrap(), own, "nobody reviews their own work");
        *todo.entry(r["reviewer"].as_str().unwrap().to_string()).or_default() += 1;
    }
    assert!((1..=4).all(|n| todo[&mail(n)] == 2), "{todo:?}");
    assert!(subs.values().all(|s| by_submission(*s) == 2));
    drain(&t.k).await;
    assert_eq!(t.notes(&who[1], "Work to review: Essay").await, 1, "told once");

    // 3. A fifth hands in; the rerun adds only what is missing.
    subs.insert(mail(5), uid(&t.insert(&who[4], "LmsAssignmentSubmission", json!({"assignment": work.to_string(), "answer": "Essay of 5"})).await));
    let again = t.act(&teacher, "LmsAssignment", work, "assign_reviews", json!({})).await;
    assert_eq!((again["assigned"].clone(), again["short"].clone()), (json!(2), json!(0)), "{again}");
    let list = reviews().await;
    assert_eq!(list.len(), 10);
    let pairs: BTreeSet<(String, String)> = list.iter().map(|r| (r["submission"].as_str().unwrap().into(), r["reviewer"].as_str().unwrap().into())).collect();
    assert_eq!(pairs.len(), 10, "no pair twice");
    assert_eq!(t.act(&teacher, "LmsAssignment", work, "assign_reviews", json!({})).await["assigned"], json!(0), "a third run adds nothing");
    // Few submissions: fewer reviewers than asked, and the shortfall is said.
    let small = uid(&t.insert(&teacher, "LmsAssignment", json!({"title": "Small", "course": course.to_string(), "peer_reviews": 2})).await);
    t.chapter(&teacher, course, "More", &[json!({"title": "Small", "lesson_type": "Assignment", "assignment": small.to_string()})]).await;
    for n in 1..=2 {
        t.insert(&who[n - 1], "LmsAssignmentSubmission", json!({"assignment": small.to_string(), "answer": "x"})).await;
    }
    let ran = t.act(&teacher, "LmsAssignment", small, "assign_reviews", json!({})).await;
    assert_eq!((ran["assigned"].clone(), ran["short"].clone()), (json!(2), json!(2)), "{ran}");
    // Only the course's instructors run it; an assignment that asks for none refuses.
    assert!(t.try_act(&who[0], "LmsAssignment", work, "assign_reviews", json!({})).await.is_err());
    let none = uid(&t.insert(&teacher, "LmsAssignment", json!({"title": "None", "course": course.to_string()})).await);
    assert!(t.try_act(&teacher, "LmsAssignment", none, "assign_reviews", json!({})).await.is_err());

    // 4. A reviewer reads only the work given to them, anonymously unless the assignment says otherwise.
    let first = subs[&mail(1)];
    let on_first = list.iter().find(|r| r["submission"] == json!(first.to_string())).unwrap();
    let (rid, reviewer) = (uid(on_first), on_first["reviewer"].as_str().unwrap().to_string());
    let reviewer_ctx = who.iter().find(|w| w.email == reviewer).unwrap().clone();
    let outsider = who.iter().find(|w| w.email != reviewer && w.email != mail(1)).unwrap().clone();
    let page = t.page(Some(&reviewer_ctx), &format!("reviews/{rid}")).await;
    assert_eq!(page["work"]["answer"], json!("Essay of 1"));
    assert!(page["work"]["author_name"].is_null(), "{page}");
    assert_eq!(page["assignment"]["rubric"]["title"], json!("Essay"));
    assert_eq!(page["work"]["file"], json!(format!("/api/app/lms/reviews/{rid}/file")));
    let file = served(&t.k, t.tenant, t.call(Some(&reviewer_ctx), "GET", &format!("reviews/{rid}/file")).await.expect("the file")).await;
    assert_eq!((file.status, file.body.clone()), (200, b"%PDF-1.4 essay of one".to_vec()));
    assert!(t.page(Some(&reviewer_ctx), "reviews").await["reviews"].as_array().unwrap().iter().any(|r| r["id"] == json!(rid.to_string())));
    for who_ in [&outsider, &who[0]] {
        assert!(t.call(Some(who_), "GET", &format!("reviews/{rid}")).await.is_err(), "{}", who_.email);
        assert!(t.call(Some(who_), "GET", &format!("reviews/{rid}/file")).await.is_err(), "{}", who_.email);
    }
    t.update(&teacher, "LmsAssignment", work, json!({"peer_anonymous": false})).await;
    assert_eq!(t.page(Some(&reviewer_ctx), &format!("reviews/{rid}")).await["work"]["author_name"], json!("Learner 1"));
    t.update(&teacher, "LmsAssignment", work, json!({"peer_anonymous": true})).await;

    // 5. A review is done once, with the rubric's score; nobody else does it, and it needs words.
    let before = t.get("LmsAssignmentSubmission", first).await;
    assert!(
        field_error(
            t.try_act(&reviewer_ctx, "LmsPeerReview", rid, "review", json!({"comment": "  ", "rubric": {"Argument": "Strong", "Style": "Clear"}})).await,
            "comment"
        )
        .contains("required")
    );
    assert!(field_error(t.try_act(&reviewer_ctx, "LmsPeerReview", rid, "review", json!({"comment": "Good"})).await, "rubric").contains("level"));
    assert!(
        t.try_act(&outsider, "LmsPeerReview", rid, "review", json!({"comment": "Mine now", "rubric": {"Argument": "Strong", "Style": "Clear"}})).await.is_err()
    );
    let done =
        t.act(&reviewer_ctx, "LmsPeerReview", rid, "review", json!({"comment": "Clear argument.", "rubric": {"Argument": "Strong", "Style": "Clear"}})).await;
    assert_eq!((done["status"].clone(), dec(&done["score"])), (json!("Done"), n("100")), "{done}");
    assert!(
        t.try_act(&reviewer_ctx, "LmsPeerReview", rid, "review", json!({"comment": "Again", "rubric": {"Argument": "Weak", "Style": "Muddled"}}))
            .await
            .is_err(),
        "once"
    );
    // Nobody types a review in.
    assert!(t.try_insert(&reviewer_ctx, "LmsPeerReview", json!({"submission": first.to_string(), "reviewer": reviewer})).await.is_err());
    assert!(t.try_update(&reviewer_ctx, "LmsPeerReview", rid, json!({"comment": "changed"})).await.is_err());

    // 6. A review changes no grade.
    let after = t.get("LmsAssignmentSubmission", first).await;
    for f in ["status", "score", "passed", "feedback", "graded_by"] {
        assert_eq!(before[f], after[f], "{f}");
    }

    // 7. The author sees the reviews after the grade, without names when anonymous.
    let page = t.page(Some(&who[0]), &format!("lessons/{}", lessons[0])).await;
    let reviews_seen = &page["assignment"]["submissions"][0]["peer_reviews"];
    assert_eq!(
        (reviews_seen["asked"].clone(), reviews_seen["done"].clone(), reviews_seen["shown"].as_array().unwrap().len()),
        (json!(2), json!(1), 0),
        "{reviews_seen}"
    );
    t.act(&teacher, "LmsAssignmentSubmission", first, "grade", json!({"rubric": {"Argument": "Weak", "Style": "Clear"}})).await;
    let page = t.page(Some(&who[0]), &format!("lessons/{}", lessons[0])).await;
    let shown = &page["assignment"]["submissions"][0]["peer_reviews"]["shown"];
    assert_eq!(shown.as_array().unwrap().len(), 1, "{shown}");
    assert_eq!(shown[0]["comment"], json!("Clear argument."));
    assert!(shown[0]["reviewer_name"].is_null(), "anonymous: no name");
    t.update(&teacher, "LmsAssignment", work, json!({"peer_anonymous": false})).await;
    let page = t.page(Some(&who[0]), &format!("lessons/{}", lessons[0])).await;
    assert!(page["assignment"]["submissions"][0]["peer_reviews"]["shown"][0]["reviewer_name"].is_string());

    // 8. Both operations go through the gate.
    let inv = |key: &str| Invocation::new("lms.lms_assignment.assign_reviews", json!({"id": work})).key(key);
    assert!(!t.k.invoke(&teacher, inv("r1")).await.expect("assigned").repeated);
    assert!(t.k.invoke(&teacher, inv("r1")).await.expect("repeat").repeated);
    let second = list.iter().find(|r| r["submission"] != json!(first.to_string()) && r["reviewer"].as_str() == Some(&reviewer)).map(uid);
    if let Some(second) = second {
        let rv = Invocation::new(
            "lms.lms_peer_review.review",
            json!({"id": second, "params": {"comment": "Fine", "rubric": {"Argument": "Weak", "Style": "Clear"}}}),
        )
        .key("v1");
        assert!(!t.k.invoke(&reviewer_ctx, rv.clone()).await.expect("reviewed").repeated);
        assert!(t.k.invoke(&reviewer_ctx, rv).await.expect("repeat").repeated);
    }

    // 9. Erasing a reviewer blanks their words.
    t.k.erase_personal_data(&t.admin, &reviewer, "his request").await.expect("erasure");
    assert_eq!(
        t.count("select count(*) from e_lms_peer_review x where x.tenant_id = $1 and x.assignment = $2 and x::text ilike '%' || $3 || '%'", work, &reviewer)
            .await,
        0
    );
}

// ───────────────────────────── lms-12: group assignments ─────────────────────────────

/// A group assignment placed in a lesson of the course: (assignment, lesson).
async fn group_assignment(t: &T, teacher: &Ctx, course: Uuid, title: &str, extra: Value) -> (Uuid, Uuid) {
    let mut v = json!({"title": title, "course": course.to_string(), "group_work": true});
    v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
    let a = uid(&t.insert(teacher, "LmsAssignment", v).await);
    let (_, lessons) =
        t.chapter(teacher, course, title, &[json!({"title": title, "lesson_type": "Assignment", "assignment": a.to_string(), "required": false})]).await;
    (a, lessons[0])
}

#[test]
fn group_assignments() {
    run(groups());
}

async fn groups() {
    let t = boot("groups", vec![], &[], |_| {}).await;
    let teacher = t.user("teacher@groups.test", "Tara Teacher", "Instructor").await;
    let mut who = Vec::new();
    for n in 1..=5 {
        who.push(t.user(&format!("l{n}@groups.test"), &format!("Learner {n}"), "Learner").await);
    }
    let outsider = t.user("out@groups.test", "Olga Out", "Learner").await;
    let mail = |n: usize| format!("l{n}@groups.test");
    let (course, _) = course_of(&t, &teacher, "Teamwork", 1, json!({})).await;
    let slug = t.get("LmsCourse", course).await["slug"].as_str().unwrap().to_string();
    let all: Vec<String> = (1..=5).map(mail).collect();
    enrol(&t, &teacher, course, &all.iter().map(String::as_str).collect::<Vec<_>>()).await;
    let (project, lesson) = group_assignment(&t, &teacher, course, "Project", json!({})).await;
    let group = |name: &str, members: &[usize]| json!({"assignment": project.to_string(), "group_name": name, "members": members.iter().map(|m| json!({"learner": mail(*m)})).collect::<Vec<_>>()});

    // 1. A learner is in one group of an assignment, also when two groups are saved at once.
    let a = uid(&t.insert(&teacher, "LmsAssignmentGroup", group("Alpha", &[1, 2])).await);
    t.insert(&teacher, "LmsAssignmentGroup", group("Beta", &[3])).await;
    assert!(field_error(t.try_insert(&teacher, "LmsAssignmentGroup", group("Gamma", &[2, 4])).await, "learner").contains("Alpha"));
    let make = |name: &'static str| {
        let (k, teacher, v) = (t.k.clone(), teacher.clone(), group(name, &[4]));
        async move { k.insert(&teacher, "LmsAssignmentGroup", obj(v)).await }
    };
    let (x, y) = tokio::join!(tokio::spawn(make("Race A")), tokio::spawn(make("Race B")));
    assert_eq!([x.unwrap().is_ok(), y.unwrap().is_ok()].iter().filter(|o| **o).count(), 1, "one group takes the learner");

    // 2. Only enrolled learners are grouped, and only authors group.
    let stranger = json!({"assignment": project.to_string(), "group_name": "Delta", "members": [{"learner": "out@groups.test"}]});
    assert!(field_error(t.try_insert(&teacher, "LmsAssignmentGroup", stranger).await, "learner").contains("not enrolled"));
    assert!(t.try_insert(&who[0], "LmsAssignmentGroup", group("Mine", &[5])).await.is_err(), "a learner does not group");
    let plain = uid(&t.insert(&teacher, "LmsAssignment", json!({"title": "Solo", "course": course.to_string()})).await);
    assert!(
        field_error(
            t.try_insert(&teacher, "LmsAssignmentGroup", json!({"assignment": plain.to_string(), "group_name": "X", "members": [{"learner": mail(5)}]})).await,
            "assignment"
        )
        .contains("not group work")
    );
    let _ = &outsider;

    // 4. A learner without a group cannot hand in.
    let ungrouped = err(t.try_insert(&who[4], "LmsAssignmentSubmission", json!({"assignment": project.to_string(), "answer": "mine"})).await);
    assert!(ungrouped.to_string().contains("no group"), "{ungrouped:?}");
    assert_eq!(t.page(Some(&who[4]), &format!("lessons/{lesson}")).await["assignment"]["can_submit"], json!(false));

    // 3. One member hands in for the group; the others are told who did.
    let sub = uid(&t.insert(&who[0], "LmsAssignmentSubmission", json!({"assignment": project.to_string(), "answer": "Our project"})).await);
    assert_eq!(t.get("LmsAssignmentSubmission", sub).await["group"], json!(a.to_string()));
    let second = err(t.try_insert(&who[1], "LmsAssignmentSubmission", json!({"assignment": project.to_string(), "answer": "Also ours"})).await);
    assert!(second.to_string().contains("waiting to be graded") && second.to_string().contains("Learner 1"), "{second:?}");
    let mate = t.page(Some(&who[1]), &format!("lessons/{lesson}")).await;
    assert_eq!(mate["assignment"]["group"]["name"], json!("Alpha"));
    assert_eq!(mate["assignment"]["group"]["waiting_by"], json!("Learner 1"));
    assert_eq!(mate["assignment"]["can_submit"], json!(false));
    // Two members at once, in another assignment: one piece of work.
    let (race_work, _) = group_assignment(&t, &teacher, course, "Race work", json!({})).await;
    t.insert(
        &teacher,
        "LmsAssignmentGroup",
        json!({"assignment": race_work.to_string(), "group_name": "Pair", "members": [{"learner": mail(3)}, {"learner": mail(4)}]}),
    )
    .await;
    let hand = |n: usize| {
        let (k, ctx) = (t.k.clone(), who[n].clone());
        async move { k.insert(&ctx, "LmsAssignmentSubmission", obj(json!({"assignment": race_work.to_string(), "answer": format!("From {n}")}))).await }
    };
    let (x, y) = tokio::join!(tokio::spawn(hand(2)), tokio::spawn(hand(3)));
    let (x, y) = (x.unwrap(), y.unwrap());
    assert_eq!([x.is_ok(), y.is_ok()].iter().filter(|o| **o).count(), 1, "{x:?} {y:?}");
    assert_eq!(t.count("select count(*) from e_lms_assignment_submission where tenant_id = $1 and assignment = $2 and $3 = $3", race_work, "").await, 1);

    // 5. The grade reaches every member: a Graded row of their own, their lesson, a message each.
    let graded = t.act(&teacher, "LmsAssignmentSubmission", sub, "grade", json!({"score": "80", "feedback": "Well done together"})).await;
    assert_eq!(graded["submission"]["status"], json!("Graded"));
    let copy = t.list(&t.admin, "LmsAssignmentSubmission", json!({"learner": mail(2), "assignment": project.to_string()})).await.unwrap();
    assert_eq!(copy.len(), 1);
    assert_eq!(
        (copy[0]["status"].clone(), dec(&copy[0]["score"]), copy[0]["passed"].clone(), copy[0]["copied_from"].clone()),
        (json!("Graded"), n("80"), json!(true), json!(sub.to_string()))
    );
    assert_eq!(copy[0]["feedback"], json!("Well done together"));
    assert!(copy[0]["answer"].is_null(), "the work stays on the group's submission");
    let progress = t.list(&t.admin, "LmsLessonProgress", json!({"learner": mail(2), "lesson": lesson.to_string()})).await.unwrap();
    assert_eq!(progress.len(), 1, "her lesson is completed");
    drain(&t.k).await;
    assert_eq!(t.notes(&who[1], "Your group's work was graded").await, 1);
    assert_eq!(t.notes(&who[0], "Assignment graded").await, 1);
    assert_eq!(t.notes(&who[0], "Your group's work was graded").await, 0, "the author keeps the usual notice");
    let page = t.page(Some(&who[1]), &format!("lessons/{lesson}")).await;
    assert_eq!(page["assignment"]["submissions"][0]["copied"], json!(true));
    assert_eq!(page["assignment"]["passed"], json!(true));

    // 6. A regrade updates the copies and makes no new ones.
    t.act(&teacher, "LmsAssignmentSubmission", sub, "grade", json!({"score": "90"})).await;
    let copy = t.list(&t.admin, "LmsAssignmentSubmission", json!({"learner": mail(2), "assignment": project.to_string()})).await.unwrap();
    assert_eq!((copy.len(), dec(&copy[0]["score"])), (1, n("90")));

    // 7. A copy is not graded or edited.
    let copy_id = uid(&copy[0]);
    assert!(err(t.try_act(&teacher, "LmsAssignmentSubmission", copy_id, "grade", json!({"score": "10"})).await).to_string().contains("group's submission"));
    assert!(t.try_update(&who[1], "LmsAssignmentSubmission", copy_id, json!({"answer": "mine now"})).await.is_err());
    assert!(t.try_update(&teacher, "LmsAssignmentSubmission", copy_id, json!({"score": "100"})).await.is_err());
    // A group that has handed in is not deleted.
    assert!(t.k.delete(&teacher, "LmsAssignmentGroup", a, None).await.is_err());

    // 8. Sent back for revision, any member may hand in again.
    let winner = if x.is_ok() { 2 } else { 3 };
    let first = t.list(&t.admin, "LmsAssignmentSubmission", json!({"assignment": race_work.to_string()})).await.unwrap().remove(0);
    t.act(&teacher, "LmsAssignmentSubmission", uid(&first), "grade", json!({"outcome": "Needs Revision", "feedback": "Again"})).await;
    let other = 5 - winner; // index 2 <-> 3
    let again = t.try_insert(&who[other], "LmsAssignmentSubmission", json!({"assignment": race_work.to_string(), "answer": "Second try"})).await;
    assert!(again.is_ok(), "{again:?}");

    // 10. Peer reviewers are never teammates, and copies are not reviewed.
    let (reviewed, _) = group_assignment(&t, &teacher, course, "Reviewed", json!({"peer_reviews": 1})).await;
    for (name, members) in [("A", vec![1, 2]), ("B", vec![3, 4]), ("C", vec![5])] {
        t.insert(&teacher, "LmsAssignmentGroup", json!({"assignment": reviewed.to_string(), "group_name": name, "members": members.iter().map(|m| json!({"learner": mail(*m)})).collect::<Vec<_>>()})).await;
    }
    let mut subs = Vec::new();
    for n in [1, 3, 5] {
        subs.push(uid(&t.insert(&who[n - 1], "LmsAssignmentSubmission", json!({"assignment": reviewed.to_string(), "answer": format!("Group of {n}")})).await));
    }
    t.act(&teacher, "LmsAssignmentSubmission", subs[0], "grade", json!({"score": "50"})).await;
    let ran = t.act(&teacher, "LmsAssignment", reviewed, "assign_reviews", json!({})).await;
    assert_eq!((ran["submissions"].clone(), ran["assigned"].clone()), (json!(3), json!(3)), "the copy is not counted: {ran}");
    for r in t.list(&t.admin, "LmsPeerReview", json!({"assignment": reviewed.to_string()})).await.unwrap() {
        assert_ne!(r["reviewer"], json!(mail(2)), "a teammate who did not hand in reviews nothing");
        assert!(subs.iter().any(|s| r["submission"] == json!(s.to_string())), "only the groups' own work is reviewed");
    }

    // groups_lock_keeps_a_learner_in_one_group: the test holds the assignment's groups lock, a group's save waits for it,
    // another group takes the learner meanwhile, and the waiting save then sees that group.
    let (locked, _) = group_assignment(&t, &teacher, course, "Lockstep", json!({})).await;
    let in_group = |name: &str| json!({"assignment": locked.to_string(), "group_name": name, "members": [{"learner": mail(1)}]});
    let mut held = t.k.db.tenant_tx(t.tenant).await.unwrap();
    advisory(&mut held, &format!("lms:groups:{}:{locked}", t.tenant)).await;
    let second = {
        let (k, teacher, v) = (t.k.clone(), teacher.clone(), in_group("G2"));
        tokio::spawn(async move { k.insert(&teacher, "LmsAssignmentGroup", obj(v)).await })
    };
    assert!(blocked(&t).await, "the save waits for the assignment's groups");
    t.k.insert_tx(&teacher, &mut held, "LmsAssignmentGroup", obj(in_group("G1"))).await.expect("G1 takes the learner meanwhile");
    held.commit().await.unwrap();
    assert!(field_error(second.await.unwrap(), "learner").contains("G1"), "the waiting save sees the group made meanwhile");
    let _ = &slug;
}

// ───────────────────────────── lms-13: completions reach HR through its operation ─────────────────────────────

#[test]
fn completions_reach_hr_through_its_operation() {
    run(people());
}

async fn people() {
    use chrono::Duration;
    let (t, company) = boot_hr_linked("people", None).await;
    let manager = t.user("manager@people.test", "Mona Manager", "LMS Manager").await;
    let today = manager.today();
    let mut who = HashMap::new();
    for n in ["asha", "ben", "chen"] {
        who.insert(n, t.user(&format!("{n}@people.test"), n, "Learner").await);
    }
    let email = |n: &str| format!("{n}@people.test");
    // Asha and Ben are employees; Chen is not.
    let mut employees = HashMap::new();
    for n in ["asha", "ben"] {
        employees.insert(
            n,
            uid(&t
                .insert(&t.admin, "Employee", json!({"first_name": n, "company": company.to_string(), "date_of_joining": "2024-06-01", "user": email(n)}))
                .await),
        );
    }
    let (course, lessons) =
        course_of(&t, &manager, "Data Protection", 1, json!({"issue_certificate": true, "certificate_valid_days": 30, "recertify_before_days": 5})).await;
    let made = enrol(&t, &manager, course, &[&email("asha"), &email("ben"), &email("chen")]).await;
    let records = |n: &str| {
        let (t, e) = (&t, employees[n]);
        async move { t.list(&t.admin, "TrainingRecord", json!({"employee": e.to_string()})).await.unwrap() }
    };

    // 1. A completed course is one training record, made by HR's operation, with a receipt of Learn's call.
    finish(&t, &who["asha"], made[&email("asha")], &lessons).await;
    let mine = records("asha").await;
    assert_eq!(mine.len(), 1);
    assert_eq!((mine[0]["program_name"].clone(), mine[0]["source"].clone()), (json!("Data Protection"), json!(format!("lms:{}", made[&email("asha")]))));
    assert_eq!((mine[0]["completed_on"].clone(), mine[0]["valid_until"].clone()), (json!(today.to_string()), json!((today + Duration::days(30)).to_string())));
    let receipts: Vec<_> = receipts_of(&t).await.into_iter().filter(|r| r.1 == "hr.employee.record_training").collect();
    assert_eq!(receipts.len(), 1, "{receipts:?}");
    assert_eq!(receipts[0].0.as_deref(), Some("lms"), "the call is Learn's");

    // 2. Completing again records nothing more.
    for _ in 0..2 {
        ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("maintenance");
    }
    assert_eq!(records("asha").await.len(), 1);

    // a_completion_reaches_hr_once: the same completion recorded again (the upkeep completes the enrolment a second and a
    // third time) reaches HR under the one key: one training record, one receipt.
    let asha_enrolment = made[&email("asha")];
    for _ in 0..2 {
        t.sql("update e_lms_enrollment set status = 'Active' where tenant_id = $1 and id = $2", asha_enrolment).await;
        ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("maintenance");
        assert_eq!(t.get("LmsEnrollment", asha_enrolment).await["status"], json!("Completed"), "the upkeep completes it again");
    }
    assert_eq!(records("asha").await.len(), 1, "one completion, one training record");
    let keyed = receipts_of(&t)
        .await
        .into_iter()
        .filter(|r| r.0.as_deref() == Some("lms") && r.1 == "hr.employee.record_training" && r.2.contains(&format!("training:{asha_enrolment}")))
        .count();
    assert_eq!(keyed, 1, "one receipt under the key training:{{enrollment}}");

    // 4. Someone who is not an employee completes without a record.
    finish(&t, &who["chen"], made[&email("chen")], &lessons).await;
    assert_eq!(t.get("LmsEnrollment", made[&email("chen")]).await["status"], json!("Completed"));
    assert_eq!(t.list(&t.admin, "TrainingRecord", json!({})).await.unwrap().len(), 1, "only Asha's");

    // 3. A recertification is its own record.
    finish(&t, &who["ben"], made[&email("ben")], &lessons).await;
    ferrum_app_lms::maintenance_at(&t.k, t.tenant, noon(today + Duration::days(26))).await.unwrap();
    let again = t.list(&t.admin, "LmsEnrollment", json!({"course": course.to_string(), "learner": email("ben")})).await.unwrap();
    assert_eq!(again.len(), 2, "recertified");
    let next = again.iter().find(|e| e["status"] == json!("Active")).map(uid).expect("the new enrolment");
    finish(&t, &who["ben"], next, &lessons).await;
    assert_eq!(records("ben").await.len(), 2);

    // 9. Learn names no HR table.
    let source = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/enrollment.rs")).unwrap();
    for table in ["TrainingRecord", "TrainingProgram", "\"Employee\""] {
        assert!(!source.contains(table), "src/enrollment.rs still names {table}");
    }
}

#[test]
fn without_the_connector_nothing_is_written_to_hr() {
    run(unlinked());
}

async fn unlinked() {
    let (t, company) = boot_hr("unlinked").await;
    let manager = t.user("manager@unlinked.test", "Mona Manager", "LMS Manager").await;
    let asha = t.user("asha@unlinked.test", "Asha", "Learner").await;
    t.insert(
        &t.admin,
        "Employee",
        json!({"first_name": "asha", "company": company.to_string(), "date_of_joining": "2024-06-01", "user": "asha@unlinked.test"}),
    )
    .await;
    let (course, lessons) = course_of(&t, &manager, "Data Protection", 1, json!({})).await;
    let made = enrol(&t, &manager, course, &["asha@unlinked.test"]).await;
    finish(&t, &asha, made["asha@unlinked.test"], &lessons).await;
    assert_eq!(t.get("LmsEnrollment", made["asha@unlinked.test"]).await["status"], json!("Completed"));
    assert!(t.list(&t.admin, "TrainingRecord", json!({})).await.unwrap().is_empty(), "nothing is written to HR");
    assert!(receipts_of(&t).await.iter().all(|r| r.1 != "hr.employee.record_training"));
}

#[test]
fn a_refusal_by_hr_does_not_undo_the_completion() {
    run(refused());
}

async fn refused() {
    // The connector asks for a version of HR that does not exist: the gate refuses each call.
    let (t, company) = boot_hr_linked("refused", Some("^99")).await;
    let manager = t.user("manager@refused.test", "Mona Manager", "LMS Manager").await;
    let asha = t.user("asha@refused.test", "Asha", "Learner").await;
    t.insert(&t.admin, "Employee", json!({"first_name": "asha", "company": company.to_string(), "date_of_joining": "2024-06-01", "user": "asha@refused.test"}))
        .await;
    let (course, lessons) = course_of(&t, &manager, "Data Protection", 1, json!({"issue_certificate": true})).await;
    let made = enrol(&t, &manager, course, &["asha@refused.test"]).await;
    finish(&t, &asha, made["asha@refused.test"], &lessons).await;
    let done = t.get("LmsEnrollment", made["asha@refused.test"]).await;
    assert_eq!(done["status"], json!("Completed"));
    assert!(done["certificate"].is_string(), "the certificate is issued");
    assert!(t.list(&t.admin, "TrainingRecord", json!({})).await.unwrap().is_empty(), "no record");
}

// ───────────────────────────── S8-A-LMS: the Learning dashboard ─────────────────────────────

/// A person holding each of `roles`.
async fn person(t: &T, email: &str, roles: &[&str]) -> Ctx {
    let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
    let id = t.k.create_user(&t.admin, email, email, Some(PW), &roles, false).await.expect("user");
    t.k.load_ctx(t.tenant, id, None, "it".into()).await.expect("ctx")
}

#[test]
fn lms_items_install_and_show_with_an_instructors_rights() {
    run(learning_dashboard());
}

async fn learning_dashboard() {
    let t = boot_with(
        "learning",
        ferrum_studio::packages().expect("Studio's packages"),
        &[],
        |h| {
            let studio: Vec<String> = ferrum_studio::packages().unwrap().iter().map(|p| p.name().to_string()).collect();
            h.app("studio", &studio, ferrum_studio::register);
            h.own("studio", &studio);
        },
        None,
    )
    .await;
    let teacher = t.user("teacher@learning.test", "Tara Teacher", "Instructor").await;
    let today = teacher.today();
    let yesterday = today - chrono::Duration::days(1);
    let mut who = HashMap::new();
    for n in ["a1", "a2", "a3", "b1"] {
        who.insert(n, t.user(&format!("{n}@learning.test"), n, "Learner").await);
    }
    let (a, a_lessons) = course_of(&t, &teacher, "Course A", 1, json!({})).await;
    let (b, _) = course_of(&t, &teacher, "Course B", 1, json!({})).await;
    let in_a = enrol(&t, &teacher, a, &["a1@learning.test", "a2@learning.test", "a3@learning.test"]).await;
    let in_b = enrol(&t, &teacher, b, &["b1@learning.test"]).await;
    finish(&t, &who["a1"], in_a["a1@learning.test"], &a_lessons).await;
    // B's enrolment was due yesterday; so was A's completed one, which is not overdue.
    for e in [in_b["b1@learning.test"], in_a["a1@learning.test"]] {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        sqlx::query("update e_lms_enrollment set due_date = $3 where tenant_id = $1 and id = $2")
            .bind(t.tenant)
            .bind(e)
            .bind(yesterday)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    // Studio arrives after the app, and the dashboard with it: a bad item fails this install with the item named.
    t.k.install_packages(t.tenant, &["studio".into()]).await.expect("Studio arrives, and the Learning dashboard with it");
    let manager = person(&t, "manager@learning.test", &["LMS Manager", "Studio User"]).await;
    let learner = person(&t, "learner@learning.test", &["Learner", "Studio User"]).await;
    let listed = ferrum_studio::builder::list(&t.k, &manager, "Dashboard", None, None, Some("lms")).await.unwrap();
    assert_eq!(listed["rows"].as_array().map(Vec::len), Some(1), "the package's dashboard is found by its package: {listed}");
    let board = vid(&listed["rows"][0]["id"]);
    let seen: HashMap<String, Value> = ferrum_studio::builder::dashboard_read(&t.k, &manager, board, &Map::new(), true).await.expect("an LMS Manager opens it")
        ["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (i["i"].as_str().unwrap().to_string(), i["widget"].clone()))
        .collect();
    for (i, want) in [("active", 3), ("enrolled", 4), ("completed", 1), ("overdue", 1)] {
        assert_eq!(dec(&seen[i]["value"]), Decimal::from(want), "{i}: the exact figure, {:?}", seen.get(i));
    }
    let by_course: BTreeMap<String, Decimal> =
        seen["by_course"]["data"]["rows"].as_array().unwrap().iter().map(|r| (r["course"].as_str().unwrap().to_string(), dec(&r["count()"]))).collect();
    assert_eq!(by_course, BTreeMap::from([(a.to_string(), Decimal::from(3)), (b.to_string(), Decimal::from(1))]));
    for chart in ["by_month", "by_state", "certificates"] {
        assert!(seen.contains_key(chart), "{chart} is on the dashboard");
    }
    // Not shared with a learner: its existence is not told.
    let e = ferrum_studio::builder::dashboard_read(&t.k, &learner, board, &Map::new(), false).await.expect_err("not shared with learners");
    assert_eq!(e.code(), "not_found");
}

// ───────────────────────────── S11-C8: course evaluations through Forms ─────────────────────────────

/// Learn with the Forms app; with `connector`, the Course Evaluations connector (`lms_forms`) installed too.
async fn boot_forms(slug: &str, connector: bool) -> T {
    let mut extra = ferrum_app_forms::packages().expect("Forms' packages");
    if connector {
        extra.extend(ferrum_app_lms::packages().expect("app packages").into_iter().filter(|p| p.name() == "lms_forms"));
    }
    let installs: &[&str] = if connector { &["forms", "lms_forms"] } else { &["forms"] };
    boot(slug, extra, installs, |h| {
        h.app("forms", &[], ferrum_app_forms::register);
        h.own("forms", &ferrum_app_forms::packages().unwrap().iter().map(|p| p.name().to_string()).collect::<Vec<_>>());
    })
    .await
}

/// A published NPS survey.
async fn survey(t: &T, title: &str, publish: bool) -> Uuid {
    let form = uid(&t
        .insert(
            &t.admin,
            "Form",
            json!({"title": title, "kind": "Survey", "min_fill_seconds": 0, "survey_metric": "NPS", "metric_question": "nps", "survey_cooldown_days": 0,
               "questions": [{"key": "nps", "label": "How likely are you to recommend this course?", "question_type": "nps", "required": true}]}),
        )
        .await);
    if publish {
        t.act(&t.admin, "Form", form, "publish", json!({})).await;
    }
    form
}

/// Forms says an evaluation was answered, as its event does: ids and the score, never an answer.
async fn evaluated(t: &T, enrollment: Uuid, score: &str, revision: i64) {
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    let payload = json!({"form": Uuid::now_v7(), "invitation": Uuid::now_v7(), "response": Uuid::now_v7(), "revision": revision, "subject_entity": "LmsEnrollment",
                         "subject_id": enrollment.to_string(), "event_key": format!("course-evaluation:{enrollment}:1"), "metric": "NPS", "metric_score": score});
    ferrum_kernel::outbox::enqueue(&mut tx, t.tenant, "forms.survey_answered", Some("FormResponse"), None, payload).await.unwrap();
    tx.commit().await.unwrap();
    drain(&t.k).await;
}

/// How many answered the course's evaluation, and their average score.
async fn evaluation_of(t: &T, course: Uuid) -> (i64, Decimal) {
    let c = t.get("LmsCourse", course).await;
    (c["lfrm_answers"].as_i64().unwrap_or(0), dec(&c["lfrm_score"]))
}

/// Invitations of `form` under `key`.
async fn invited(t: &T, form: Uuid, key: &str) -> i64 {
    t.count("select count(*) from e_form_invitation where tenant_id = $1 and form = $2 and event_key = $3", form, key).await
}

#[test]
fn a_completed_enrolment_gets_one_evaluation() {
    run(evaluations());
}

async fn evaluations() {
    let t = boot_forms("evaluations", true).await;
    let teacher = t.user("teacher@evaluations.test", "Tara Teacher", "Instructor").await;
    let ann = t.user("ann@evaluations.test", "Ann Lee", "Learner").await;
    let ben = t.user("ben@evaluations.test", "Ben Ray", "Learner").await;
    let form = survey(&t, "How was the course?", true).await;
    t.insert(&t.admin, "LmsSettings", json!({"lfrm_evaluation_form": form.to_string()})).await;
    let (course, lessons) = course_of(&t, &teacher, "Rust Basics", 1, json!({})).await;
    let made = enrol(&t, &teacher, course, &["ann@evaluations.test", "ben@evaluations.test"]).await;
    let (ea, eb) = (made["ann@evaluations.test"], made["ben@evaluations.test"]);

    // Ann completes: one invitation for this completion, asked once however often it is completed again.
    finish(&t, &ann, ea, &lessons).await;
    let key = format!("course-evaluation:{ea}:1");
    assert_eq!(invited(&t, form, &key).await, 1, "one invitation for the completion");
    t.sql("update e_lms_enrollment set status = 'Active' where tenant_id = $1 and id = $2", ea).await;
    ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("maintenance");
    assert_eq!(t.get("LmsEnrollment", ea).await["status"], json!("Completed"), "completed again by the upkeep");
    assert_eq!(invited(&t, form, &key).await, 1, "still one");
    let asked = receipts_of(&t).await.into_iter().filter(|r| r.1 == "forms.form.send_survey" && r.2.contains(&key)).count();
    assert_eq!(asked, 1, "one call under the key");

    // Her answer comes back by Forms' event: on the enrolment and in the course's count and average.
    evaluated(&t, ea, "9", 1).await;
    assert_eq!(dec(&t.get("LmsEnrollment", ea).await["lfrm_score"]), n("9"));
    assert_eq!(evaluation_of(&t, course).await, (1, n("9.00")));
    evaluated(&t, ea, "9", 1).await;
    assert_eq!(evaluation_of(&t, course).await, (1, n("9.00")), "the same event again changes nothing");
    evaluated(&t, ea, "7", 2).await;
    assert_eq!(dec(&t.get("LmsEnrollment", ea).await["lfrm_score"]), n("7"));
    assert_eq!(evaluation_of(&t, course).await, (1, n("7.00")), "a later revision replaces her score");
    evaluated(&t, ea, "9", 1).await;
    assert_eq!(evaluation_of(&t, course).await, (1, n("7.00")), "an older revision changes nothing");

    // Ben answers too: two answers, their average.
    finish(&t, &ben, eb, &lessons).await;
    evaluated(&t, eb, "10", 1).await;
    assert_eq!(evaluation_of(&t, course).await, (2, n("8.50")));
}

#[test]
fn without_forms_a_completion_is_as_before() {
    run(no_evaluations());
}

async fn no_evaluations() {
    let t = boot_forms("plain-completion", false).await;
    let teacher = t.user("teacher@plain-completion.test", "Tara Teacher", "Instructor").await;
    let ann = t.user("ann@plain-completion.test", "Ann Lee", "Learner").await;
    survey(&t, "How was the course?", true).await;
    let (course, lessons) = course_of(&t, &teacher, "Rust Basics", 1, json!({})).await;
    let made = enrol(&t, &teacher, course, &["ann@plain-completion.test"]).await;
    finish(&t, &ann, made["ann@plain-completion.test"], &lessons).await;
    assert_eq!(t.get("LmsEnrollment", made["ann@plain-completion.test"]).await["status"], json!("Completed"));
    assert!(receipts_of(&t).await.iter().all(|r| r.1 != "forms.form.send_survey"), "nothing is asked of Forms");
}

#[test]
fn an_unpublished_form_does_not_stop_the_completion() {
    run(unpublished_evaluation());
}

async fn unpublished_evaluation() {
    let t = boot_forms("draft-survey", true).await;
    let teacher = t.user("teacher@draft-survey.test", "Tara Teacher", "Instructor").await;
    let ann = t.user("ann@draft-survey.test", "Ann Lee", "Learner").await;
    let form = survey(&t, "Not yet", false).await;
    t.insert(&t.admin, "LmsSettings", json!({"lfrm_evaluation_form": form.to_string()})).await;
    let (course, lessons) = course_of(&t, &teacher, "Rust Basics", 1, json!({})).await;
    let made = enrol(&t, &teacher, course, &["ann@draft-survey.test"]).await;
    let e = made["ann@draft-survey.test"];
    finish(&t, &ann, e, &lessons).await;
    assert_eq!(t.get("LmsEnrollment", e).await["status"], json!("Completed"), "the completion stands");
    assert_eq!(invited(&t, form, &format!("course-evaluation:{e}:1")).await, 0, "no invitation");
}

// ───────────────────────────── S3-10: subscriptions and team seats ─────────────────────────────

/// What the Finance double answers: (a customer's id, or a person's address for "their own customers", holds, seats).
static HOLDERS: Mutex<Vec<(String, bool, String)>> = Mutex::new(Vec::new());
/// While set, the Finance double answers `Unavailable`.
static FINANCE_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn holder(who: &str, holds: bool, seats: &str) {
    let mut h = HOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    h.retain(|x| x.0 != who);
    h.push((who.to_string(), holds, seats.to_string()));
}

/// Finance's access check as interface S states it (S3-2 is not on ERP's main): package `finance` 0.3.0 with
/// `SubscriptionAccess` and its query `holds`, answered by [`FinanceDouble`] from [`HOLDERS`].
fn finance_double() -> ferrum_meta::Package {
    let mut files = BTreeMap::new();
    files.insert(
        "package.yaml".to_string(),
        "package: finance\nversion: 0.3.0\nlabel: Finance (test double)\ndepends: [selling]\nroles:\n\
         \x20 - name: Learner\n    permissions: [{entity: SubscriptionAccess, read: true}]\n\
         \x20 - name: LMS Manager\n    permissions: [{entity: SubscriptionAccess, read: true}]\n"
            .to_string(),
    );
    files.insert(
        "entities/access.yaml".to_string(),
        "- name: SubscriptionAccess\n  label: Subscription Access\n  kind: master\n  title_field: access_name\n\
         \x20 agent: {money: false, decides: false, sends: false}\n  fields:\n\
         \x20   - {name: access_name, type: data, required: true, unique: true}\n  actions:\n\
         \x20   - name: holds\n      label: Holds\n      permission: read\n      read_only: true\n      hidden: true\n\
         \x20     params: [{name: customer, type: link, to: Customer, label: Customer}]\n\
         \x20     contract: {effect: query, returns: {type: object, properties: {holds: {type: boolean}, seats: {type: string}, subscriptions: {type: array}}}, completion: \"Whether the customer holds the access now\"}\n"
            .to_string(),
    );
    ferrum_meta::catalog::load_package_files(&files).expect("finance double")
}

struct FinanceDouble;

#[async_trait::async_trait]
impl ferrum_kernel::DocHook for FinanceDouble {
    async fn action(&self, hc: &mut ferrum_kernel::HookCtx<'_>, name: &str, _doc: &Doc, params: &Value) -> ferrum_kernel::Result<Option<Value>> {
        if name != "holds" {
            return Ok(None);
        }
        if FINANCE_DOWN.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::Unavailable("Finance is not answering".into()));
        }
        let held = HOLDERS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let answer = match params.get("customer").and_then(Value::as_str) {
            Some(customer) => held.iter().find(|h| h.0 == customer).map(|h| (h.1, h.2.clone())),
            // The person asking's own customers; the engine is everyone's.
            None if hc.ctx.is_system => held.iter().find(|h| h.1).map(|h| (true, h.2.clone())),
            None => held.iter().find(|h| h.0 == hc.ctx.email.to_lowercase()).map(|h| (h.1, h.2.clone())),
        };
        let (holds, seats) = answer.unwrap_or((false, "0".into()));
        Ok(Some(json!({"holds": holds, "seats": seats, "subscriptions": []})))
    }
}

/// The apps a workspace selling courses runs beside Learn: ERP, Commerce (the invoice, the item, the promotions) and
/// Payments (the money, with its local stand-in provider).
fn register_selling(h: &mut HookRegistry) {
    h.app("erp", &[], ferrum_app_erp::register);
    h.own("erp", &ferrum_app_erp::packages().unwrap().iter().map(|p| p.name().to_string()).collect::<Vec<_>>());
    h.app("commerce", &[], ferrum_app_commerce::register);
    h.own("commerce", &ferrum_app_commerce::packages().unwrap().iter().map(|p| p.name().to_string()).collect::<Vec<_>>());
    h.app("payments", &[], ferrum_app_payments::register);
    h.own("payments", &ferrum_app_payments::packages().unwrap().iter().map(|p| p.name().to_string()).collect::<Vec<_>>());
}

/// [`register_selling`] and the Finance double.
fn register_subscriptions(h: &mut HookRegistry) {
    register_selling(h);
    h.app("finance", &[], |h| {
        h.register("SubscriptionAccess", Arc::new(FinanceDouble));
    });
    h.own("finance", &["finance".to_string()]);
}

/// Learn selling courses: ERP, Commerce, Payments and Paid Courses, with `extra` packages (and `installs`) beside them.
async fn boot_selling(slug: &str, mut extra: Vec<ferrum_meta::Package>, installs: &[&str], register: fn(&mut HookRegistry)) -> T {
    let mut packages = ferrum_app_erp::packages().expect("ERP's packages");
    packages.extend(
        ferrum_app_commerce::packages()
            .expect("Commerce's packages")
            .into_iter()
            .filter(|p| !["commerce_subscriptions", "commerce_telecom"].contains(&p.name())),
    );
    packages.extend(ferrum_app_payments::packages().expect("Payments' packages"));
    packages.extend(ferrum_app_lms::packages().expect("app packages").into_iter().filter(|p| p.name() == "lms_payments"));
    packages.append(&mut extra);
    let mut all = vec!["commerce", "payments", "lms_payments"];
    all.extend(installs);
    // The payer's page is at the server's public address.
    let settings = KernelSettings { public_url: Some("https://ferrum.example.test".into()), ..Default::default() };
    boot_full(slug, packages, &all, register, Some(Arc::new(NoMail)), settings).await
}

/// Learn selling courses with Course Subscriptions and the Finance double.
async fn boot_subscriptions(slug: &str) -> T {
    HOLDERS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    FINANCE_DOWN.store(false, std::sync::atomic::Ordering::SeqCst);
    let mut extra: Vec<_> = ferrum_app_lms::packages().expect("app packages").into_iter().filter(|p| p.name() == "lms_subscriptions").collect();
    extra.push(finance_double());
    boot_selling(slug, extra, &["finance", "lms_subscriptions"], register_subscriptions).await
}

/// A published course of one lesson at `price`, sold as an item of its own and included in `access` when given: (course, item).
async fn priced(t: &T, teacher: &Ctx, title: &str, price: &str, access: Option<Uuid>) -> (Uuid, Uuid) {
    let services = t.list(&t.admin, "ItemGroup", json!({"group_name": "Services"})).await.unwrap().remove(0);
    let nos = t.list(&t.admin, "Uom", json!({"uom_name": "Nos"})).await.unwrap().remove(0);
    let code = format!("COURSE-{}", Uuid::now_v7().simple());
    let item = uid(&t
        .insert(&t.admin, "Item", json!({"item_code": code, "item_name": title, "item_group": services["id"], "stock_uom": nos["id"], "is_stock_item": false}))
        .await);
    let mut c =
        json!({"title": title, "visibility": "Public", "lpay_price": price, "lpay_item": item.to_string(), "instructors": [{"instructor": teacher.email}]});
    if let Some(a) = access {
        c["lsub_access"] = json!(a.to_string());
    }
    let course = uid(&t.insert(teacher, "LmsCourse", c).await);
    t.chapter(teacher, course, "Main", &[json!({"title": "Only"})]).await;
    t.update(teacher, "LmsCourse", course, json!({"status": "Published"})).await;
    (course, item)
}

/// A published course of one lesson priced 100.00, included in `access` when given.
async fn priced_course(t: &T, teacher: &Ctx, title: &str, access: Option<Uuid>) -> Uuid {
    priced(t, teacher, title, "100", access).await.0
}

/// A workspace selling courses with one subscription access: (t, teacher, manager, access, customer Acme).
async fn subscribed(slug: &str) -> (T, Ctx, Ctx, Uuid, Uuid) {
    let t = boot_subscriptions(slug).await;
    let teacher = t.user(&format!("teacher@{slug}.test"), "Tara Teacher", "Instructor").await;
    let manager = t.user(&format!("manager@{slug}.test"), "Mona Manager", "LMS Manager").await;
    let access = uid(&t.insert(&t.admin, "SubscriptionAccess", json!({"access_name": "All courses"})).await);
    let acme = uid(&t.insert(&t.admin, "Customer", json!({"customer_name": "Acme Teams"})).await);
    (t, teacher, manager, access, acme)
}

fn seat(access: Uuid, customer: Uuid, learner: &str) -> Value {
    json!({"access": access.to_string(), "customer": customer.to_string(), "learner": learner})
}

#[test]
fn a_learner_holding_the_access_enrols_without_buying() {
    run(holding_enrols());
}

async fn holding_enrols() {
    let (t, teacher, _, access, _) = subscribed("subs-own").await;
    let ann = t.user("ann@subs-own.test", "Ann Lee", "Learner").await;
    let ben = t.user("ben@subs-own.test", "Ben Ray", "Learner").await;
    holder("ann@subs-own.test", true, "1");
    let course = priced_course(&t, &teacher, "Included Rust", Some(access)).await;
    let page = t.page(Some(&ann), "courses/included-rust").await["course"].clone();
    assert_eq!((page["included"].clone(), page["can_enroll"].clone()), (json!(true), json!(true)), "{page}");
    t.try_insert(&ann, "LmsEnrollment", json!({"course": course.to_string()})).await.expect("Ann's customer holds the access: she enrols without buying");
    assert_eq!(t.count("select count(*) from e_lms_course_purchase where tenant_id = $1 and course = $2 and $3 = $3", course, "").await, 0, "no purchase");
    let refused = t.try_insert(&ben, "LmsEnrollment", json!({"course": course.to_string()})).await;
    assert!(field_error(refused, "course").contains("this course is paid"), "Ben holds nothing");
}

#[test]
fn a_seat_holder_enrols() {
    run(seat_enrols());
}

async fn seat_enrols() {
    let (t, teacher, manager, access, acme) = subscribed("subs-seat").await;
    let cara = t.user("cara@subs-seat.test", "Cara Diaz", "Learner").await;
    holder(&acme.to_string(), true, "2");
    let course = priced_course(&t, &teacher, "Team Rust", Some(access)).await;
    let made = t.insert(&manager, "LmsSeat", seat(access, acme, "Cara@Subs-Seat.test")).await;
    assert_eq!((made["learner"].clone(), made["assigned_by"].clone()), (json!("cara@subs-seat.test"), json!(manager.email)));
    t.try_insert(&cara, "LmsEnrollment", json!({"course": course.to_string()})).await.expect("a seat of a customer who holds the access");
}

#[test]
fn seats_never_exceed_the_quantity() {
    run(seat_count());
}

async fn seat_count() {
    let (t, _, manager, access, acme) = subscribed("subs-count").await;
    for n in ["dan", "eve", "fay", "gus", "hal"] {
        t.user(&format!("{n}@subs-count.test"), n, "Learner").await;
    }
    holder(&acme.to_string(), true, "2");
    let mail = |n: &str| format!("{n}@subs-count.test");
    t.insert(&manager, "LmsSeat", seat(access, acme, &mail("dan"))).await;
    let eve = uid(&t.insert(&manager, "LmsSeat", seat(access, acme, &mail("eve"))).await);
    let third = t.try_insert(&manager, "LmsSeat", seat(access, acme, &mail("fay"))).await;
    assert!(field_error(third, "learner").contains("every seat of this subscription is taken (2 of 2)"));
    const SEATS: &str = "select count(*) from e_lms_seat where tenant_id = $1 and access = $2 and $3 = $3";
    // Two saves at once for the last seat: one takes it.
    t.k.delete(&manager, "LmsSeat", eve, None).await.expect("a seat freed");
    let take = |n: &'static str| {
        let (k, manager, v) = (t.k.clone(), manager.clone(), seat(access, acme, &format!("{n}@subs-count.test")));
        async move { k.insert(&manager, "LmsSeat", obj(v)).await }
    };
    let (x, y) = tokio::join!(tokio::spawn(take("fay")), tokio::spawn(take("gus")));
    assert_eq!([x.unwrap().is_ok(), y.unwrap().is_ok()].iter().filter(|o| **o).count(), 1, "one takes the last seat");
    assert_eq!(t.count(SEATS, access, "").await, 2);
    // The same, made certain: the test holds the seats' lock, a save waits for it, another takes the seat meanwhile.
    let last: Vec<Doc> = t.list(&t.admin, "LmsSeat", json!({"access": access.to_string()})).await.unwrap();
    let freed = last.iter().find(|s| s["learner"] != json!(mail("dan"))).map(uid).unwrap();
    t.k.delete(&manager, "LmsSeat", freed, None).await.expect("a seat freed again");
    let mut held = t.k.db.tenant_tx(t.tenant).await.unwrap();
    advisory(&mut held, &format!("lms-seat:{}:{access}:{acme}", t.tenant)).await;
    let waiting = tokio::spawn(take("hal"));
    assert!(blocked(&t).await, "the save waits for the customer's seats");
    t.k.insert_tx(&manager, &mut held, "LmsSeat", obj(seat(access, acme, &mail("eve")))).await.expect("Eve takes the seat meanwhile");
    held.commit().await.unwrap();
    assert!(field_error(waiting.await.unwrap(), "learner").contains("taken (2 of 2)"), "the waiting save sees the seat taken");
    assert_eq!(t.count(SEATS, access, "").await, 2, "never more seats than the subscription holds");
}

#[test]
fn one_learner_is_not_seated_twice() {
    run(seated_twice());
}

async fn seated_twice() {
    let (t, _, manager, access, acme) = subscribed("subs-twice").await;
    t.user("cara@subs-twice.test", "Cara Diaz", "Learner").await;
    holder(&acme.to_string(), true, "5");
    t.insert(&manager, "LmsSeat", seat(access, acme, "cara@subs-twice.test")).await;
    let again = t.try_insert(&manager, "LmsSeat", seat(access, acme, "CARA@subs-twice.test")).await;
    assert!(field_error(again, "learner").contains("has a seat of this subscription already"));
    holder(&acme.to_string(), false, "5");
    let lapsed = t.try_insert(&manager, "LmsSeat", seat(access, acme, "dan@subs-twice.test")).await;
    assert!(field_error(lapsed, "customer").contains("does not hold this subscription now"));
}

#[test]
fn a_lapsed_subscription_stops_new_enrolments() {
    run(lapsed_subscription());
}

async fn lapsed_subscription() {
    let (t, teacher, _, access, _) = subscribed("subs-lapse").await;
    let ann = t.user("ann@subs-lapse.test", "Ann Lee", "Learner").await;
    holder("ann@subs-lapse.test", true, "1");
    let first = priced_course(&t, &teacher, "First Rust", Some(access)).await;
    let enrolled = t.insert(&ann, "LmsEnrollment", json!({"course": first.to_string()})).await;
    holder("ann@subs-lapse.test", false, "0");
    let second = priced_course(&t, &teacher, "Second Rust", Some(access)).await;
    let refused = t.try_insert(&ann, "LmsEnrollment", json!({"course": second.to_string()})).await;
    assert!(field_error(refused, "course").contains("this course is paid"), "a lapsed subscription stops new enrolments");
    assert_eq!(t.get("LmsEnrollment", uid(&enrolled)).await["status"], json!("Active"), "the earlier enrolment stays");
}

#[test]
fn finance_unavailable_means_not_included() {
    run(finance_down());
}

async fn finance_down() {
    let (t, teacher, _, access, _) = subscribed("subs-down").await;
    let ann = t.user("ann@subs-down.test", "Ann Lee", "Learner").await;
    holder("ann@subs-down.test", true, "1");
    let course = priced_course(&t, &teacher, "Down Rust", Some(access)).await;
    FINANCE_DOWN.store(true, std::sync::atomic::Ordering::SeqCst);
    let refused = t.try_insert(&ann, "LmsEnrollment", json!({"course": course.to_string()})).await;
    FINANCE_DOWN.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(field_error(refused, "course").contains("this course is paid"), "not included, and not an error of the server");
}

#[test]
fn seat_emails_are_erased() {
    run(seat_erasure());
}

async fn seat_erasure() {
    let (t, _, manager, access, acme) = subscribed("subs-erase").await;
    t.user("cara@subs-erase.test", "Cara Diaz", "Learner").await;
    holder(&acme.to_string(), true, "2");
    let made = uid(&t.insert(&manager, "LmsSeat", seat(access, acme, "cara@subs-erase.test")).await);
    t.k.erase_personal_data(&t.admin, "cara@subs-erase.test", "her request").await.expect("erasure");
    assert_eq!(
        t.count("select count(*) from e_lms_seat x where x.tenant_id = $1 and x.id = $2 and x::text ilike '%' || $3 || '%'", made, "cara@subs-erase.test")
            .await,
        0,
        "the seat keeps no address"
    );
}

// ───────────────────────────── M4: courses paid through Payments ─────────────────────────────
// These replace the Commerce payment scenario (`paid_courses_end_to_end`): which of its assertions each carries over is
// listed in reports/lms-final-STATE.md.

/// `ctx` as a person at a screen, having just shown it is them (who decides on money does it so).
async fn at_screen(t: &T, ctx: &Ctx) -> Ctx {
    use ferrum_kernel::zones::{Credential, Entry, Placed, Zones};
    let entry = Arc::new(Entry { zones: Arc::new(Zones::default()), placed: Placed::Nowhere, address: "10.1.2.3".into(), credential: Credential::Cookie });
    let c = t.k.request_ctx_as(ctx.tenant, ctx.user, None, ctx.request_id.clone(), &entry, true).await.expect("at a screen");
    Ctx { proof: ferrum_kernel::controls::Proof::Person { at: Some(chrono::Utc::now()), staff: true }, ..c }
}

/// Every job due, taking only rows no other runner holds.
async fn run_jobs(k: &Kernel) {
    for _ in 0..20 {
        let mut tx = k.db.system_tx().await.expect("tx");
        sqlx::query("update job set run_at = now() where id in (select id from job where status = 'queued' and run_at > now() for update skip locked)")
            .execute(&mut *tx)
            .await
            .expect("jobs due");
        tx.commit().await.expect("commit");
        if k.run_jobs_once(4).await.unwrap_or(0) == 0 {
            break;
        }
    }
}

/// A workspace selling courses through Payments' manual account (a bank transfer a Payments Manager marks received).
struct Shop {
    t: T,
    cashier: Ctx,
    teacher: Ctx,
    manager: Ctx,
    account: Uuid,
    company: Uuid,
}

async fn shop(slug: &str) -> Shop {
    let t = boot_selling(slug, vec![], &[], register_selling).await;
    let a = at_screen(&t, &t.admin).await;
    let inr = t.list(&a, "Currency", json!({"code": "INR"})).await.unwrap().remove(0);
    let company = uid(&t.insert(&a, "Company", json!({"company_name": "Acme Academy", "abbr": "AA", "default_currency": inr["id"]})).await);
    let bank = t.list(&a, "Account", json!({"account_name": "Primary Bank", "company": company.to_string()})).await.unwrap().remove(0);
    let account = uid(&t
        .insert(
            &a,
            "PaymentAccount",
            json!({"account_name": "Bank transfer", "company": company.to_string(), "currency": inr["id"], "capture": "Automatic",
                   "clearing_account": bank["id"], "instructions": "Pay to account 12345"}),
        )
        .await);
    run_jobs(&t.k).await;
    let cashier = t.user(&format!("cashier@{slug}.test"), "Cass Cashier", "Payments Manager").await;
    let cashier = at_screen(&t, &cashier).await;
    let teacher = t.user(&format!("teacher@{slug}.test"), "Tara Teacher", "Instructor").await;
    let manager = t.user(&format!("manager@{slug}.test"), "Mona Manager", "LMS Manager").await;
    t.insert(&manager, "LmsSettings", json!({"lpay_company": company.to_string(), "lpay_payment_account": account.to_string(), "lpay_refund_days": 14})).await;
    Shop { t, cashier, teacher, manager, account, company }
}

impl Shop {
    /// The purchase's payment, as Payments keeps it.
    async fn payment_of(&self, purchase: Uuid) -> Doc {
        let pi = vid(&self.t.get("LmsCoursePurchase", purchase).await["payment"]);
        self.t.get("PaymentIntent", pi).await
    }
    /// The bank transfer for the purchase's payment arrives (`amount`), and Payments' events are heard.
    async fn pay(&self, purchase: Uuid, amount: &str) {
        let pi = vid(&self.t.get("LmsCoursePurchase", purchase).await["payment"]);
        self.t.act(&self.cashier, "PaymentIntent", pi, "mark_received", json!({"amount": amount, "reference": format!("TRF-{purchase}")})).await;
        drain(&self.t.k).await;
    }
    /// Payments says, again or wrongly, that something happened to the purchase's payment: a hint only.
    async fn hint(&self, purchase: Uuid, topic: &str) {
        let p = self.payment_of(purchase).await;
        let mut tx = self.t.k.db.tenant_tx(self.t.tenant).await.unwrap();
        let payload = json!({"intent": p["id"], "source_entity": "LmsCoursePurchase", "source_id": p["source_id"], "purpose": "course"});
        ferrum_kernel::outbox::enqueue(&mut tx, self.t.tenant, topic, Some("PaymentIntent"), None, payload).await.unwrap();
        tx.commit().await.unwrap();
        drain(&self.t.k).await;
    }
    async fn enrolments(&self, course: Uuid, learner: &str) -> i64 {
        self.t.count("select count(*) from e_lms_enrollment where tenant_id = $1 and course = $2 and learner = $3 and status = 'Active'", course, learner).await
    }
    async fn intents(&self, source: Uuid) -> i64 {
        self.t.count("select count(*) from e_payment_intent where tenant_id = $1 and source_id = $2::text and $3 = $3", source, "").await
    }
}

#[test]
fn buying_a_course_enrols_on_capture() {
    run(buying());
}

async fn buying() {
    let shop = shop("buying").await;
    let t = &shop.t;
    let ann = t.user("ann@buying.test", "Ann Lee", "Learner").await;
    let (course, _) = priced(t, &shop.teacher, "Rust for Teams", "100.00", None).await;
    let bought = t.act(&ann, "LmsCourse", course, "buy", json!({})).await;
    let purchase = vid(&bought["purchase"]["id"]);
    assert_eq!((bought["purchase"]["status"].clone(), dec(&bought["purchase"]["amount"])), (json!("Awaiting Payment"), n("100")));
    let p = t.get("LmsCoursePurchase", purchase).await;
    let invoice = vid(&p["sales_invoice"]);
    let inv = t.get("SalesInvoice", invoice).await;
    assert_eq!((inv["docstatus"].clone(), dec(&inv["grand_total"])), (json!(1), n("100")), "one invoice of 100.00");
    let pi = shop.payment_of(purchase).await;
    assert_eq!(
        (dec(&pi["amount"]), pi["source_entity"].clone(), pi["source_id"].clone(), pi["purpose"].clone(), pi["invoice"].clone()),
        (n("100"), json!("LmsCoursePurchase"), json!(purchase.to_string()), json!("course"), json!(invoice.to_string()))
    );
    assert_eq!(bought["purchase"]["payment_url"], pi["pay_url"], "the way to pay is Payments' page");
    // Pressed again while it may be paid: the same purchase and the same payment.
    let again = t.act(&ann, "LmsCourse", course, "buy", json!({})).await;
    assert_eq!(again["purchase"]["id"], bought["purchase"]["id"]);
    assert_eq!(shop.intents(purchase).await, 1);
    assert_eq!(t.count("select count(*) from e_lms_course_purchase where tenant_id = $1 and course = $2 and $3 = $3", course, "").await, 1);
    // Asked of Payments by Learn, for Ann, once, under the purchase's key.
    let created: Vec<_> = receipts_of(t).await.into_iter().filter(|r| r.1 == "payments.payment_intent.create").collect();
    assert_eq!(created, [(Some("lms".to_string()), "payments.payment_intent.create".to_string(), format!("lms:course:{purchase}:0"), Some(ann.user))]);
    // Nobody else reads her purchase.
    let ben = t.user("ben@buying.test", "Ben Ray", "Learner").await;
    assert!(t.k.get(&ben, "LmsCoursePurchase", purchase, false).await.is_err(), "nobody else's purchase");

    // The transfer arrives: Paid, enrolled once, the invoice settled by Payments' own entry.
    shop.pay(purchase, "100").await;
    let p = t.get("LmsCoursePurchase", purchase).await;
    assert_eq!(p["status"], json!("Paid"));
    assert_eq!(shop.enrolments(course, "ann@buying.test").await, 1);
    assert_eq!(dec(&t.get("SalesInvoice", invoice).await["outstanding_amount"]), n("0"));
    shop.hint(purchase, "payments.intent_captured").await;
    shop.hint(purchase, "payments.intent_captured").await;
    assert_eq!(shop.enrolments(course, "ann@buying.test").await, 1, "the capture heard again: still one enrolment");
    assert_eq!(t.get("LmsCoursePurchase", purchase).await["enrollment"], p["enrollment"]);
    let refused = t.try_act(&ann, "LmsCourse", course, "buy", json!({})).await;
    assert!(err(refused).to_string().contains("you are enrolled in this course already"));
    // Withdrawn after the refund period (no refund): buying again is refused, the purchase stands.
    t.sql("update e_lms_course_purchase set paid_at = now() - interval '20 days' where tenant_id = $1 and id = $2", purchase).await;
    t.act(&ann, "LmsEnrollment", vid(&p["enrollment"]), "withdraw", json!({})).await;
    assert!(err(t.try_act(&ann, "LmsCourse", course, "buy", json!({})).await).to_string().contains("you have bought this course"));
    let _ = (&shop.account, &shop.company, &shop.manager);
}

#[test]
fn a_bundle_enrols_each_course_once() {
    run(bundle());
}

async fn bundle() {
    let shop = shop("bundle").await;
    let t = &shop.t;
    let ben = t.user("ben@bundle.test", "Ben Ray", "Learner").await;
    let mut courses = vec![];
    let mut items = vec![];
    for title in ["Async Rust", "Unsafe Rust", "Embedded Rust"] {
        let (c, i) = priced(t, &shop.teacher, title, "100", None).await;
        courses.push(c);
        items.push(json!({"item": i.to_string(), "qty": "1"}));
    }
    let pair = uid(&t
        .insert(
            &t.admin,
            "Promotion",
            json!({"company": shop.company.to_string(), "priority": 1, "title": "Three for 240", "gives": "Bundle Price", "amount": "240", "channels": "Learn",
                   "bundle_items": items}),
        )
        .await);
    let bundle = t
        .insert(
            &shop.manager,
            "LmsCourseBundle",
            json!({"title": "Rust in Depth", "promotion": pair.to_string(), "courses": courses.iter().map(|c| json!({"course": c.to_string()})).collect::<Vec<_>>()}),
        )
        .await;
    let bought = t.act(&ben, "LmsCourseBundle", uid(&bundle), "buy", json!({})).await;
    let ids: Vec<Uuid> = bought["purchases"].as_array().unwrap().iter().map(|p| vid(&p["id"])).collect();
    assert_eq!(ids.len(), 3);
    let source = *ids.iter().min().unwrap();
    let pi = shop.payment_of(source).await;
    assert_eq!((dec(&pi["amount"]), pi["source_id"].clone()), (n("240"), json!(source.to_string())), "one payment of 240.00 for the three");
    for p in &ids {
        assert_eq!(t.get("LmsCoursePurchase", *p).await["payment"], pi["id"], "the three share it");
    }
    shop.pay(source, "240").await;
    for (c, p) in courses.iter().zip(&ids) {
        assert_eq!(shop.enrolments(*c, "ben@bundle.test").await, 1);
        assert_eq!(t.get("LmsCoursePurchase", *p).await["status"], json!("Paid"));
    }
    shop.hint(source, "payments.intent_captured").await;
    for c in &courses {
        assert_eq!(shop.enrolments(*c, "ben@bundle.test").await, 1, "each course once");
    }
}

#[test]
fn withdrawing_in_time_refunds_through_payments() {
    run(withdrawing());
}

async fn withdrawing() {
    let shop = shop("refunds").await;
    let t = &shop.t;
    let ann = t.user("ann@refunds.test", "Ann Lee", "Learner").await;
    let ben = t.user("ben@refunds.test", "Ben Ray", "Learner").await;
    let (course, _) = priced(t, &shop.teacher, "Rust Refunds", "100.00", None).await;
    let purchase = vid(&t.act(&ann, "LmsCourse", course, "buy", json!({})).await["purchase"]["id"]);
    shop.pay(purchase, "100").await;
    let enrolment = vid(&t.get("LmsCoursePurchase", purchase).await["enrollment"]);

    // Within the 14 days: a credit note of all of it, and one refund asked of Payments, which a person there approves.
    t.act(&ann, "LmsEnrollment", enrolment, "withdraw", json!({})).await;
    let p = t.get("LmsCoursePurchase", purchase).await;
    assert_eq!(p["status"], json!("Refund Requested"));
    let note = t.get("SalesInvoice", vid(&p["credit_note"])).await;
    assert_eq!((dec(&note["grand_total"]), note["return_against"].clone()), (n("-100"), p["sales_invoice"].clone()));
    let refund = t.get("PaymentRefund", vid(&p["payment_refund"])).await;
    assert_eq!((dec(&refund["amount"]), refund["status"].clone()), (n("100"), json!("Requested")), "asked with approve: false");
    // Enrolling again is refused (refunded), so no second withdrawal can ask again; and the refund is asked once.
    assert!(field_error(t.try_act(&ann, "LmsEnrollment", enrolment, "reactivate", json!({})).await, "course").contains("buy it"), "refunded");
    let refunds: Vec<_> = receipts_of(t).await.into_iter().filter(|r| r.1 == "payments.payment_intent.refund").collect();
    assert_eq!(refunds.len(), 1);
    assert_eq!(refunds[0].2, format!("lms:course-refund:{purchase}"), "keyed by the purchase");
    assert_eq!(
        t.count("select count(*) from e_payment_refund where tenant_id = $1 and intent = $2 and $3 = $3", vid(&p["payment"]), "").await,
        1,
        "one refund"
    );

    // After the 14 days: no refund; the enrolment is withdrawn, the money kept.
    let later = vid(&t.act(&ben, "LmsCourse", course, "buy", json!({})).await["purchase"]["id"]);
    shop.pay(later, "100").await;
    let e = vid(&t.get("LmsCoursePurchase", later).await["enrollment"]);
    t.sql("update e_lms_course_purchase set paid_at = now() - interval '15 days' where tenant_id = $1 and id = $2", later).await;
    t.act(&ben, "LmsEnrollment", e, "withdraw", json!({})).await;
    let p = t.get("LmsCoursePurchase", later).await;
    assert_eq!((p["status"].clone(), p["payment_refund"].clone()), (json!("Paid"), Value::Null));
    assert_eq!(t.get("LmsEnrollment", e).await["status"], json!("Withdrawn"));
}

#[test]
fn a_lapsed_purchase_is_cancelled_after_reading_its_payment() {
    run(lapsed_purchase());
}

async fn lapsed_purchase() {
    let shop = shop("lapsed").await;
    let t = &shop.t;
    let ann = t.user("ann@lapsed.test", "Ann Lee", "Learner").await;
    let ben = t.user("ben@lapsed.test", "Ben Ray", "Learner").await;
    let (course, _) = priced(t, &shop.teacher, "Rust Lapses", "100.00", None).await;

    // Ann's payment expires: her purchase is cancelled with its invoice.
    let purchase = vid(&t.act(&ann, "LmsCourse", course, "buy", json!({})).await["purchase"]["id"]);
    let invoice = vid(&t.get("LmsCoursePurchase", purchase).await["sales_invoice"]);
    t.sql("update e_payment_intent set status = 'Expired' where tenant_id = $1 and source_id = $2::text", purchase).await;
    shop.hint(purchase, "payments.intent_expired").await;
    assert_eq!(t.get("LmsCoursePurchase", purchase).await["status"], json!("Cancelled"));
    assert_eq!(t.get("SalesInvoice", invoice).await["docstatus"], json!(2), "its invoice cancelled");

    // Ben's is paid, but the event says it expired (a wrong hint): the payment read says Captured, so he is enrolled.
    let paid = vid(&t.act(&ben, "LmsCourse", course, "buy", json!({})).await["purchase"]["id"]);
    let pi = vid(&t.get("LmsCoursePurchase", paid).await["payment"]);
    t.act(&shop.cashier, "PaymentIntent", pi, "mark_received", json!({"amount": "100", "reference": "TRF-BEN"})).await;
    {
        // The true event is lost; only the wrong one arrives.
        let mut tx = t.k.db.system_tx().await.unwrap();
        sqlx::query("delete from outbox where tenant_id = $1 and topic like 'payments.%'").bind(t.tenant).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }
    shop.hint(paid, "payments.intent_expired").await;
    assert_eq!(t.get("LmsCoursePurchase", paid).await["status"], json!("Paid"), "the payment is read, not the topic trusted");
    assert_eq!(shop.enrolments(course, "ben@lapsed.test").await, 1);
}

#[test]
fn a_late_payment_of_a_cancelled_purchase_goes_back() {
    run(late_payment());
}

async fn late_payment() {
    let shop = shop("late").await;
    let t = &shop.t;
    let chen = t.user("chen@late.test", "Chen Wu", "Learner").await;
    let (course, _) = priced(t, &shop.teacher, "Rust Late", "100.00", None).await;
    let purchase = vid(&t.act(&chen, "LmsCourse", course, "buy", json!({})).await["purchase"]["id"]);
    // Cancelled while its payment page was still open (say, by an administrator).
    t.sql("update e_lms_course_purchase set status = 'Cancelled' where tenant_id = $1 and id = $2", purchase).await;
    shop.pay(purchase, "100").await;
    let p = t.get("LmsCoursePurchase", purchase).await;
    let refund = t.get("PaymentRefund", vid(&p["payment_refund"])).await;
    assert_eq!(dec(&refund["amount"]), n("100"), "all of it goes back");
    assert_eq!(p["status"], json!("Cancelled"));
    assert_eq!(
        t.count("select count(*) from e_lms_enrollment where tenant_id = $1 and course = $2 and learner = $3", course, "chen@late.test").await,
        0,
        "no enrolment"
    );
    assert_eq!(t.notes(&chen, "Your payment for Rust Late goes back").await, 1, "told once");
    shop.hint(purchase, "payments.intent_captured").await;
    assert_eq!(t.count("select count(*) from e_payment_refund where tenant_id = $1 and intent = $2 and $3 = $3", vid(&p["payment"]), "").await, 1, "once");
}

#[test]
fn old_purchases_are_lapsed_by_the_upgrade() {
    run(old_purchases());
}

async fn old_purchases() {
    let shop = shop("upgrade").await;
    let t = &shop.t;
    let dan = t.user("dan@upgrade.test", "Dan Fox", "Learner").await;
    let (course, _) = priced(t, &shop.teacher, "Rust Before", "100.00", None).await;
    let purchase = vid(&t.act(&dan, "LmsCourse", course, "buy", json!({})).await["purchase"]["id"]);
    let invoice = vid(&t.get("LmsCoursePurchase", purchase).await["sales_invoice"]);
    {
        // A purchase of before Payments: an old Commerce request (the column the platform keeps), no payment.
        let mut tx = t.k.db.system_tx().await.unwrap();
        sqlx::query("alter table e_lms_course_purchase add column if not exists payment_request uuid").execute(&mut *tx).await.unwrap();
        sqlx::query("update e_lms_course_purchase set payment_request = gen_random_uuid(), payment = null where tenant_id = $1 and id = $2")
            .bind(t.tenant)
            .bind(purchase)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("maintenance");
    assert_eq!(t.get("LmsCoursePurchase", purchase).await["status"], json!("Cancelled"), "an old request can no longer be paid");
    assert_eq!(t.get("SalesInvoice", invoice).await["docstatus"], json!(2), "its unpaid invoice cancelled");
    let modified = t.get("LmsCoursePurchase", purchase).await["modified_at"].clone();
    ferrum_app_lms::maintenance(&t.k, t.tenant).await.expect("maintenance");
    assert_eq!(t.get("LmsCoursePurchase", purchase).await["modified_at"], modified, "a second upkeep changes nothing");
}

#[test]
fn two_presses_of_buy_make_one_payment() {
    run(two_presses());
}

async fn two_presses() {
    let shop = shop("presses").await;
    let t = &shop.t;
    let eve = t.user("eve@presses.test", "Eve Moss", "Learner").await;
    let (course, _) = priced(t, &shop.teacher, "Rust Twice", "100.00", None).await;
    let press = || {
        let (k, eve) = (t.k.clone(), eve.clone());
        async move { k.run_action(&eve, "LmsCourse", course, "buy", json!({})).await }
    };
    let (x, y) = tokio::join!(tokio::spawn(press()), tokio::spawn(press()));
    let (x, y) = (x.unwrap().expect("bought"), y.unwrap().expect("bought"));
    assert_eq!(x["purchase"]["id"], y["purchase"]["id"], "the second press finds the first one's purchase");
    assert_eq!(t.count("select count(*) from e_lms_course_purchase where tenant_id = $1 and course = $2 and $3 = $3", course, "").await, 1, "one purchase");
    let purchase = vid(&x["purchase"]["id"]);
    assert_eq!(
        t.count("select count(*) from e_sales_invoice where tenant_id = $1 and remarks like '%' || $3 || '%' and $2 = $2", course, "eve@presses.test").await,
        1,
        "one invoice"
    );
    assert_eq!(shop.intents(purchase).await, 1, "one payment");
}

// ───────────────────────────── M4: the guarantees the Commerce scenario held, on Payments ─────────────────────────────

/// Purchases, invoices, payments and receipts of operations in the workspace.
async fn counts(t: &T) -> Vec<i64> {
    let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
    let mut out = vec![];
    for table in ["e_lms_course_purchase", "e_sales_invoice", "e_payment_intent", "logic_effect"] {
        let sql = format!("select count(*) from {table}");
        out.push(sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql)).fetch_one(&mut *tx).await.unwrap());
    }
    out
}

#[test]
fn a_learner_pays_as_their_own_customer() {
    run(own_customer());
}

/// A web shop's guest under the learner's address is not their customer (anyone may type anyone's address at a guest
/// checkout): the invoice and the payment are their own customer's; two purchases at once make that customer once.
async fn own_customer() {
    let shop = shop("guests").await;
    let t = &shop.t;
    let asha = t.user("asha@guests.test", "Asha Rao", "Learner").await;
    let guest = json!({"customer_name": "Asha at the shop", "customer_type": "Individual", "email": "asha@guests.test", "commerce_guest": true});
    let guest = uid(&t.insert(&ferrum_domain::util::sys(&t.admin), "Customer", guest).await);
    let (course, _) = priced(t, &shop.teacher, "Rust Own", "100", None).await;
    let purchase = vid(&t.act(&asha, "LmsCourse", course, "buy", json!({})).await["purchase"]["id"]);
    let inv = t.get("SalesInvoice", vid(&t.get("LmsCoursePurchase", purchase).await["sales_invoice"])).await;
    assert_ne!(vid(&inv["customer"]), guest, "a customer of her own, not the web shop's guest");
    assert_eq!(shop.payment_of(purchase).await["customer"], inv["customer"], "Payments asks the invoice's customer: hers");

    // Two purchases for one address at once (two tabs, two courses): the second waits for the first, then finds its customer.
    let (first_course, _) = priced(t, &shop.teacher, "Rust One", "100", None).await;
    let (second_course, _) = priced(t, &shop.teacher, "Rust Two", "100", None).await;
    let dana = t.user("dana@guests.test", "Dana Shah", "Learner").await;
    let mut first = t.k.db.tenant_tx(t.tenant).await.unwrap();
    t.k.run_action_tx(&dana, &mut first, "LmsCourse", first_course, "buy", &json!({})).await.expect("bought");
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()").fetch_one(&mut *first).await.unwrap();
    let second = {
        let (k, dana) = (t.k.clone(), dana.clone());
        tokio::spawn(async move { k.run_action(&dana, "LmsCourse", second_course, "buy", json!({})).await })
    };
    let mut waited = false;
    for _ in 0..2400 {
        let waits: bool = sqlx::query_scalar("select exists (select 1 from pg_stat_activity where $1 = any(pg_blocking_pids(pid)))")
            .bind(pid)
            .fetch_one(&t.k.db.pool)
            .await
            .unwrap();
        if waits || second.is_finished() {
            waited = waits;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    first.commit().await.unwrap();
    second.await.unwrap().expect("bought as well");
    assert_eq!(t.list(&t.admin, "Customer", json!({"email": "dana@guests.test"})).await.unwrap().len(), 1, "two purchases at once, one customer");
    assert!(waited, "the second purchase waited for the first one");
}

#[test]
fn promotion_codes_price_a_course_paid_through_payments() {
    run(promotions());
}

/// ERP's promotions for the Learn channel price the invoice, and Payments asks what is owed on it; a code that cannot be
/// used refuses the purchase and leaves nothing of it; the promotion is counted once, on payment.
async fn promotions() {
    let shop = shop("promos").await;
    let t = &shop.t;
    let chen = t.user("chen@promos.test", "Chen Wei", "Learner").await;
    let (course, _) = priced(t, &shop.teacher, "Rust Codes", "100", None).await;
    let promo = |title: &str, percent: &str, channel: &str| {
        json!({"company": shop.company.to_string(), "priority": 1, "title": title, "gives": "Percent Off the Document", "percent": percent,
               "requires_code": true, "channels": channel})
    };
    let twenty = uid(&t.insert(&t.admin, "Promotion", promo("Learn 20", "20", "Learn")).await);
    t.insert(&t.admin, "PromotionCode", json!({"code": "LEARN20", "promotion": twenty.to_string()})).await;
    let half = uid(&t.insert(&t.admin, "Promotion", promo("Shop 50", "50", "Web Shop")).await);
    t.insert(&t.admin, "PromotionCode", json!({"code": "SHOP50", "promotion": half.to_string()})).await;

    let before = counts(t).await;
    assert!(field_error(t.try_act(&chen, "LmsCourse", course, "buy", json!({"codes": "NOPE1"})).await, "promotion_codes").contains("cannot be used"));
    assert_eq!(counts(t).await, before, "a refused code leaves nothing");

    let bought = t.act(&chen, "LmsCourse", course, "buy", json!({"codes": "learn20, shop50"})).await;
    assert_eq!(dec(&bought["purchase"]["amount"]), n("80"), "20% off on Learn; the shop's code gives nothing here");
    let purchase = vid(&bought["purchase"]["id"]);
    let inv = t.get("SalesInvoice", vid(&t.get("LmsCoursePurchase", purchase).await["sales_invoice"])).await;
    assert_eq!((inv["channel"].clone(), dec(&inv["grand_total"])), (json!("Learn"), n("80")));
    assert_eq!(dec(&shop.payment_of(purchase).await["amount"]), n("80"), "Payments asks what is owed after the code");
    shop.pay(purchase, "80").await;
    assert_eq!(shop.enrolments(course, "chen@promos.test").await, 1);
    assert_eq!(dec(&t.get("Promotion", twenty).await["used_count"]), n("1"), "counted once");
}

#[test]
fn money_back_outside_learn_ends_access_once() {
    run(money_back());
}

/// The money coming back by a way other than withdrawing ends the access: a credit note against the course's invoice
/// (the store's own refund), or a refund of all of the payment made by people in Payments: only once it is given back,
/// once, and without Learn asking a refund of its own.
async fn money_back() {
    let shop = shop("moneyback").await;
    let t = &shop.t;
    let chen = t.user("chen@moneyback.test", "Chen Wei", "Learner").await;
    let dev = t.user("dev@moneyback.test", "Dev Rao", "Learner").await;
    let (course, _) = priced(t, &shop.teacher, "Rust Back", "100", None).await;
    let learn_refunds = || async { receipts_of(t).await.into_iter().filter(|r| r.1 == "payments.payment_intent.refund").count() };

    // A credit note against the invoice.
    let purchase = vid(&t.act(&chen, "LmsCourse", course, "buy", json!({})).await["purchase"]["id"]);
    shop.pay(purchase, "100").await;
    let p = t.get("LmsCoursePurchase", purchase).await;
    let (invoice, enrolment) = (vid(&p["sales_invoice"]), vid(&p["enrollment"]));
    let note = vid(&t.act(&t.admin, "SalesInvoice", invoice, "make_credit_note", json!({})).await["id"]);
    t.k.submit(&t.admin, "SalesInvoice", note, None).await.expect("credit note");
    assert_eq!(t.get("LmsEnrollment", enrolment).await["status"], json!("Withdrawn"), "the access ends");
    let p = t.get("LmsCoursePurchase", purchase).await;
    assert_eq!((p["status"].clone(), p["credit_note"].clone()), (json!("Refund Requested"), json!(note.to_string())));
    assert!(field_error(t.try_act(&chen, "LmsEnrollment", enrolment, "reactivate", json!({})).await, "course").contains("buy it"), "and stays ended");
    assert_eq!(learn_refunds().await, 0, "the store's refund is its own: Learn asks none");

    // A refund of all of it made in Payments: asked, the access stays; given back, it ends.
    let purchase = vid(&t.act(&dev, "LmsCourse", course, "buy", json!({})).await["purchase"]["id"]);
    shop.pay(purchase, "100").await;
    let p = t.get("LmsCoursePurchase", purchase).await;
    let (pi, enrolment) = (vid(&p["payment"]), vid(&p["enrollment"]));
    let rf = vid(&t.act(&shop.cashier, "PaymentIntent", pi, "refund", json!({"reason": "Other", "note": "Goodwill"})).await["refund"]);
    drain(&t.k).await;
    assert_eq!(t.get("LmsEnrollment", enrolment).await["status"], json!("Active"), "asked is not given back");
    let second = t.user("second@moneyback.test", "Sam Second", "Payments Manager").await;
    let second = at_screen(t, &second).await;
    t.k.submit(&second, "PaymentRefund", rf, None).await.expect("approved");
    t.act(&second, "PaymentRefund", rf, "mark_paid_out", json!({"reference": "TRF-BACK"})).await;
    drain(&t.k).await;
    assert_eq!(t.get("LmsEnrollment", enrolment).await["status"], json!("Withdrawn"), "all of it given back: the access ends");
    assert_eq!(t.get("LmsCoursePurchase", purchase).await["status"], json!("Refund Requested"));
    // Heard again: nothing more.
    shop.hint(purchase, "payments.refund_succeeded").await;
    shop.hint(purchase, "payments.intent_captured").await;
    assert_eq!(t.get("LmsEnrollment", enrolment).await["status"], json!("Withdrawn"));
    assert_eq!(learn_refunds().await, 0, "Learn asks no refund of its own for money already given back");
    assert_eq!(t.count("select count(*) from e_payment_refund where tenant_id = $1 and intent = $2 and $3 = $3", pi, "").await, 1, "one refund");
    assert!(field_error(t.try_act(&dev, "LmsEnrollment", enrolment, "reactivate", json!({})).await, "course").contains("buy it"));
}

#[test]
fn a_paid_courses_sign_up_waits_for_its_payment() {
    run(paid_sign_up());
}

/// Someone with no account signs up on a paid course's public page: a purchase awaiting its payment (the way to pay on
/// the page), no enrolment; the payment enrols them.
async fn paid_sign_up() {
    use ferrum_kernel::auth::SignIn;
    use ferrum_kernel::portal_signup::{PortalSignup, SignupRequest};
    let shop = shop("paidsignup").await;
    let t = &shop.t;
    priced(t, &shop.teacher, "Rust Outside", "100", None).await;
    t.k.set_portal_signup(&t.admin, "Online Learner", Some(&PortalSignup { domains: vec![], passes: vec!["course".into()] })).await.unwrap();
    let req = SignupRequest {
        tenant: "paidsignup".into(),
        role: "Online Learner".into(),
        name: "Dev Outside".into(),
        email: "dev@outside.test".into(),
        passes: json!({"course": "rust-outside"}).as_object().cloned().unwrap(),
    };
    t.k.request_portal_signup(&req, "10.2.2.2").await.expect("asked");
    let code = mailed_code(t, "dev@outside.test").await;
    let SignIn::Session(s) = t.k.sign_in_with_code("paidsignup", "dev@outside.test", &code).await.expect("confirmed") else { panic!("a session") };
    drain(&t.k).await;
    let dev = t.k.load_ctx(t.tenant, s.user, None, "it".into()).await.unwrap();
    let theirs = t.list(&dev, "LmsCoursePurchase", json!({})).await.expect("their purchases");
    assert_eq!((theirs.len(), theirs[0]["status"].clone(), dec(&theirs[0]["amount"])), (1, json!("Awaiting Payment"), n("100")), "ordered, not enrolled");
    assert!(t.list(&dev, "LmsEnrollment", json!({})).await.unwrap().is_empty());
    let purchase = uid(&theirs[0]);
    let page = t.page(Some(&dev), "courses/rust-outside").await["course"].clone();
    assert_eq!(page["sale"]["purchase"]["payment_url"], shop.payment_of(purchase).await["pay_url"], "the way to pay is on the page");
    shop.pay(purchase, "100").await;
    let enrolled = t.list(&dev, "LmsEnrollment", json!({})).await.unwrap();
    assert_eq!((enrolled.len(), enrolled[0]["status"].clone()), (1, json!("Active")), "enrolled on payment");
}

#[test]
fn a_refusal_by_payments_leaves_nothing() {
    run(refused_purchase());
}

/// Payments refuses the payment (here: the payment account named is another company's than the invoice): the purchase
/// goes with its invoice and nothing of it is left, not even a receipt.
async fn refused_purchase() {
    let shop = shop("refusal").await;
    let t = &shop.t;
    let eli = t.user("eli@refusal.test", "Eli Park", "Learner").await;
    let (course, _) = priced(t, &shop.teacher, "Rust Refused", "100", None).await;
    let a = at_screen(t, &t.admin).await;
    let inr = t.list(&a, "Currency", json!({"code": "INR"})).await.unwrap().remove(0);
    let other = uid(&t.insert(&a, "Company", json!({"company_name": "Other Co", "abbr": "OC", "default_currency": inr["id"]})).await);
    let bank = t.list(&a, "Account", json!({"account_name": "Primary Bank", "company": other.to_string()})).await.unwrap().remove(0);
    let elsewhere = uid(&t
        .insert(
            &a,
            "PaymentAccount",
            json!({"account_name": "Other transfer", "company": other.to_string(), "currency": inr["id"], "capture": "Automatic",
                   "clearing_account": bank["id"], "instructions": "Pay to account 67890"}),
        )
        .await);
    run_jobs(&t.k).await;
    let settings = t.list(&shop.manager, "LmsSettings", json!({})).await.unwrap().remove(0);
    t.update(&shop.manager, "LmsSettings", uid(&settings), json!({"lpay_payment_account": elsewhere.to_string()})).await;

    let before = counts(t).await;
    let refused = t.try_act(&eli, "LmsCourse", course, "buy", json!({})).await;
    assert!(err(refused).to_string().contains("another company's"), "Payments' refusal, in its words");
    assert_eq!(counts(t).await, before, "no purchase, no invoice, no payment, no receipt");
    assert!(t.list(&eli, "LmsEnrollment", json!({})).await.unwrap().is_empty(), "and no access");
}

#[test]
fn turning_paid_courses_off_makes_courses_free() {
    run(paid_courses_off());
}

/// Paid Courses disabled: nothing is bought, a priced course is enrolled in like a free one, and nothing reaches
/// Commerce or Payments.
async fn paid_courses_off() {
    let shop = shop("paidoff").await;
    let t = &shop.t;
    let (course, _) = priced(t, &shop.teacher, "Rust Off", "100", None).await;
    let fay = t.user("fay@paidoff.test", "Fay Lim", "Learner").await;
    t.k.disable_packages(&t.admin, &["lms_payments".to_string()]).await.expect("disabled");
    let fay = t.k.load_ctx(t.tenant, fay.user, None, "it".into()).await.unwrap();
    let before = counts(t).await;
    assert!(t.try_act(&fay, "LmsCourse", course, "buy", json!({})).await.is_err(), "nothing to buy");
    t.insert(&fay, "LmsEnrollment", json!({"course": course.to_string()})).await;
    assert_eq!(counts(t).await, before, "enrolled with no purchase, invoice, payment or receipt");
}

#[test]
fn a_capture_taken_back_ends_access_once() {
    run(capture_reversed());
}

/// Payments takes a capture back (two people had recorded it paid, and it was not): the money is gone, so the access
/// ends as for a refund of all of it, once, and the reopened payment is voided so it is not taken a second time.
async fn capture_reversed() {
    let shop = shop("reversed").await;
    let t = &shop.t;
    let gil = t.user("gil@reversed.test", "Gil Moss", "Learner").await;
    let (course, _) = priced(t, &shop.teacher, "Rust Reversed", "100", None).await;
    let purchase = vid(&t.act(&gil, "LmsCourse", course, "buy", json!({})).await["purchase"]["id"]);
    shop.pay(purchase, "100").await;
    let p = t.get("LmsCoursePurchase", purchase).await;
    let (pi, enrolment) = (vid(&p["payment"]), vid(&p["enrollment"]));
    // What Payments' reversal leaves (`apply::reverse_hand`): the payment open to its payer again, nothing captured.
    t.sql(
        "update e_payment_intent set status = 'Awaiting Payer', captured_amount = 0, captured_at = null, ended_at = null where tenant_id = $1 and id = $2",
        pi,
    )
    .await;
    shop.hint(purchase, "payments.intent_capture_reversed").await;
    assert_eq!(t.get("LmsEnrollment", enrolment).await["status"], json!("Withdrawn"), "the money is gone: the access ends");
    assert_eq!(t.get("LmsCoursePurchase", purchase).await["status"], json!("Refund Requested"));
    let voids = || async { receipts_of(t).await.into_iter().filter(|r| r.1 == "payments.payment_intent.void").map(|r| r.2).collect::<Vec<_>>() };
    assert_eq!(voids().await, [format!("lms:course-void:{purchase}")], "its reopened payment voided");
    // Heard again: nothing more.
    shop.hint(purchase, "payments.intent_capture_reversed").await;
    assert_eq!(voids().await.len(), 1, "once");
    assert_eq!(t.get("LmsEnrollment", enrolment).await["status"], json!("Withdrawn"));
    assert!(field_error(t.try_act(&gil, "LmsEnrollment", enrolment, "reactivate", json!({})).await, "course").contains("buy it"));
}

#[test]
fn a_bundle_and_one_of_its_courses_are_never_paid_twice() {
    run(bundle_and_single());
}

/// A bundle's Buy takes the buy lock of each course it gives, the one a single Buy of that course takes: while a single
/// Buy holds it, the bundle waits, then finds the course's purchase and is refused naming it. One payment in all.
async fn bundle_and_single() {
    let shop = shop("twice").await;
    let t = &shop.t;
    let hal = t.user("hal@twice.test", "Hal Oak", "Learner").await;
    let mut courses = vec![];
    let mut items = vec![];
    for title in ["Async Twice", "Unsafe Twice"] {
        let (c, i) = priced(t, &shop.teacher, title, "100", None).await;
        courses.push(c);
        items.push(json!({"item": i.to_string(), "qty": "1"}));
    }
    let pair = uid(&t
        .insert(
            &t.admin,
            "Promotion",
            json!({"company": shop.company.to_string(), "priority": 1, "title": "Two for 150", "gives": "Bundle Price", "amount": "150", "channels": "Learn",
                   "bundle_items": items}),
        )
        .await);
    let bundle = uid(&t
        .insert(
            &shop.manager,
            "LmsCourseBundle",
            json!({"title": "Rust Twice", "promotion": pair.to_string(), "courses": courses.iter().map(|c| json!({"course": c.to_string()})).collect::<Vec<_>>()}),
        )
        .await);
    let single = *courses.iter().max().unwrap();
    // The single Buy, in a transaction of the test's own that holds the course's lock (the deterministic form of the race).
    let mut held = t.k.db.tenant_tx(t.tenant).await.unwrap();
    advisory(&mut held, &format!("lms-buy:{}:{single}:hal@twice.test", t.tenant)).await;
    let bundled = {
        let (k, hal) = (t.k.clone(), hal.clone());
        tokio::spawn(async move { k.run_action(&hal, "LmsCourseBundle", bundle, "buy", json!({})).await })
    };
    assert!(blocked(t).await, "the bundle waits for the course's buy lock");
    t.k.run_action_tx(&hal, &mut held, "LmsCourse", single, "buy", &json!({})).await.expect("bought alone");
    held.commit().await.unwrap();
    let title = t.get("LmsCourse", single).await["title"].as_str().unwrap().to_string();
    let refused = bundled.await.unwrap();
    assert!(err(refused).to_string().contains(&title), "refused, naming the course it gives already");
    assert_eq!(
        t.count(
            "select count(*) from e_payment_intent i join e_lms_course_purchase p on p.tenant_id = i.tenant_id and i.source_id = p.id::text \
             where i.tenant_id = $1 and p.learner = $3 and $2 = $2",
            single,
            "hal@twice.test"
        )
        .await,
        1,
        "one payment in all"
    );
    // And the other way: the bundle's purchase awaiting, a single Buy of its course is refused naming it.
    let other = *courses.iter().min().unwrap();
    let ivy = t.user("ivy@twice.test", "Ivy Ash", "Learner").await;
    t.act(&ivy, "LmsCourseBundle", bundle, "buy", json!({})).await;
    let other_title = t.get("LmsCourse", other).await["title"].as_str().unwrap().to_string();
    assert!(err(t.try_act(&ivy, "LmsCourse", other, "buy", json!({})).await).to_string().contains(&other_title));
}

#[test]
fn money_taken_late_is_not_a_payment_of_the_course() {
    run(late_money());
}

/// Money Payments took after the payment had ended (`late`) is not the course paid: the purchase lapses unenrolled, and
/// Learn asks no refund (Payments gives late money back itself).
async fn late_money() {
    let shop = shop("latemoney").await;
    let t = &shop.t;
    let jo = t.user("jo@latemoney.test", "Jo Pine", "Learner").await;
    let (course, _) = priced(t, &shop.teacher, "Rust Too Late", "100", None).await;
    let purchase = vid(&t.act(&jo, "LmsCourse", course, "buy", json!({})).await["purchase"]["id"]);
    let pi = vid(&t.get("LmsCoursePurchase", purchase).await["payment"]);
    // What Payments records for money that came after its payment ended.
    t.sql("update e_payment_intent set status = 'Captured', late = true, captured_amount = 100 where tenant_id = $1 and id = $2", pi).await;
    shop.hint(purchase, "payments.intent_captured").await;
    assert_eq!(t.get("LmsCoursePurchase", purchase).await["status"], json!("Cancelled"), "late money is not the course paid");
    assert_eq!(t.count("select count(*) from e_lms_enrollment where tenant_id = $1 and course = $2 and learner = $3", course, "jo@latemoney.test").await, 0);
    shop.hint(purchase, "payments.intent_captured").await;
    assert!(receipts_of(t).await.iter().all(|r| r.1 != "payments.payment_intent.refund"), "Payments gives late money back: Learn asks nothing");
}

#[test]
fn a_refund_that_failed_in_payments_is_heard_and_asked_again() {
    run(refund_failed());
}

/// A withdrawal's refund fails in Payments: the purchase says so with Payments' reason (read back, the event is a hint),
/// and an LMS manager asks it again under a key carrying the attempt.
async fn refund_failed() {
    let shop = shop("refundfail").await;
    let t = &shop.t;
    let kim = t.user("kim@refundfail.test", "Kim Lake", "Learner").await;
    let (course, _) = priced(t, &shop.teacher, "Rust Refused Back", "100", None).await;
    let purchase = vid(&t.act(&kim, "LmsCourse", course, "buy", json!({})).await["purchase"]["id"]);
    shop.pay(purchase, "100").await;
    let enrolment = vid(&t.get("LmsCoursePurchase", purchase).await["enrollment"]);
    t.act(&kim, "LmsEnrollment", enrolment, "withdraw", json!({})).await;
    let p = t.get("LmsCoursePurchase", purchase).await;
    let (pi, first) = (vid(&p["payment"]), vid(&p["payment_refund"]));
    // What Payments records when the refund fails, and its event.
    t.sql("update e_payment_refund set status = 'Failed', failure_reason = 'The bank refused it' where tenant_id = $1 and id = $2", first).await;
    t.sql("update e_payment_intent set refund_reserved = 0 where tenant_id = $1 and id = $2", pi).await;
    let failed = || async {
        let mut tx = t.k.db.tenant_tx(t.tenant).await.unwrap();
        let payload = json!({"refund": first, "intent": pi, "source_entity": "LmsCoursePurchase", "source_id": purchase.to_string(), "purpose": "course", "status": "Failed"});
        ferrum_kernel::outbox::enqueue(&mut tx, t.tenant, "payments.refund_failed", Some("PaymentRefund"), Some(first), payload).await.unwrap();
        tx.commit().await.unwrap();
        drain(&t.k).await;
    };
    failed().await;
    let p = t.get("LmsCoursePurchase", purchase).await;
    assert_eq!((p["status"].clone(), p["refund_failure"].clone()), (json!("Refund Failed"), json!("The bank refused it")), "heard, with Payments' reason");
    assert!(t.try_act(&kim, "LmsCoursePurchase", purchase, "refund_again", json!({})).await.is_err(), "a manager's decision");
    let asked = t.act(&shop.manager, "LmsCoursePurchase", purchase, "refund_again", json!({})).await;
    let second = vid(&asked["refund"]);
    assert_ne!(second, first, "a new refund");
    let p = t.get("LmsCoursePurchase", purchase).await;
    assert_eq!((p["status"].clone(), p["payment_refund"].clone()), (json!("Refund Requested"), json!(second.to_string())));
    let keys: Vec<String> = receipts_of(t).await.into_iter().filter(|r| r.1 == "payments.payment_intent.refund").map(|r| r.2).collect();
    assert_eq!(keys, [format!("lms:course-refund:{purchase}"), format!("lms:course-refund:2:{purchase}")], "the attempt is in the key");
    // The old failure heard again changes nothing; asking again needs a failed refund.
    failed().await;
    assert_eq!(t.get("LmsCoursePurchase", purchase).await["status"], json!("Refund Requested"));
    assert!(t.try_act(&shop.manager, "LmsCoursePurchase", purchase, "refund_again", json!({})).await.is_err());
}

#[test]
fn a_second_capture_taken_back_is_voided_again() {
    run(reversed_twice());
}

/// A payment voided after its capture was taken back, captured again and taken back again: it is voided again, under
/// a key of its own (the attempt), not replayed by the first void's key.
async fn reversed_twice() {
    let shop = shop("twicerev").await;
    let t = &shop.t;
    let lee = t.user("lee@twicerev.test", "Lee Fern", "Learner").await;
    let (course, _) = priced(t, &shop.teacher, "Rust Twice Back", "100", None).await;
    let purchase = vid(&t.act(&lee, "LmsCourse", course, "buy", json!({})).await["purchase"]["id"]);
    shop.pay(purchase, "100").await;
    let pi = vid(&t.get("LmsCoursePurchase", purchase).await["payment"]);
    let reopened = "update e_payment_intent set status = 'Awaiting Payer', closing = null, captured_amount = 0, captured_at = null, ended_at = null \
                    where tenant_id = $1 and id = $2";
    t.sql(reopened, pi).await;
    shop.hint(purchase, "payments.intent_capture_reversed").await;
    // Captured again by hand, and taken back again (Payments' states, set as its reversal leaves them).
    t.sql(reopened, pi).await;
    shop.hint(purchase, "payments.intent_capture_reversed").await;
    let voids: Vec<String> = receipts_of(t).await.into_iter().filter(|r| r.1 == "payments.payment_intent.void").map(|r| r.2).collect();
    assert_eq!(voids, [format!("lms:course-void:{purchase}"), format!("lms:course-void:{purchase}:1")], "voided again, under the attempt's key");
}
