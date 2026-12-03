//! Learning paths a learner has joined (LMS-02). `join` makes one `LmsPathProgress` per path and learner and
//! `advance` decides what the learner is enrolled in next: every course of the path at once, or in order, the next
//! one when the one before is completed. `advance` runs when a path is joined, when an enrolment completes and in
//! the upkeep (which retries a course that could not be joined). It applies the learner's own enrolment rules
//! (`enrollment::self_enrol_blocker`) whoever triggered it, so a path never enrols past a prerequisite or a price.

use crate::enrollment::{self, Outcome};
use crate::util::{self, b, doc_id, elevated, id, load, load_locked, s, sys};
use async_trait::async_trait;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result, Tx};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const ACTIVE: &str = "Active";
const COMPLETED: &str = "Completed";
/// Most joined learners the upkeep looks at in one round, for each of its two jobs.
const ROUND: i64 = 200;

/// On path progress: kept only by Learn (joining, the upkeep), never typed in.
pub struct ProgressHook;

#[async_trait]
impl DocHook for ProgressHook {
    async fn validate(&self, hc: &mut HookCtx<'_>, _doc: &Doc) -> Result<()> {
        if !hc.ctx.is_system {
            return Err(Error::invalid("path progress is kept by Learn when someone joins a learning path"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    Completed,
    InProgress,
    /// No live enrolment yet (or a withdrawn one).
    None,
}

/// The path's courses in order with the learner's state in each.
async fn states(ctx: &Ctx, tx: &mut Tx, path: Uuid, learner: &str) -> Result<Vec<(Uuid, String, State)>> {
    let found: Vec<(Uuid, String, bool, bool)> = sqlx::query_as(
        "select pc.course, c.title, \
         exists(select 1 from e_lms_enrollment e where e.tenant_id = pc.tenant_id and e.course = pc.course and e.learner = $3 and e.status = 'Completed'), \
         exists(select 1 from e_lms_enrollment e where e.tenant_id = pc.tenant_id and e.course = pc.course and e.learner = $3 and e.status = 'Active') \
         from e_lms_learning_path__courses pc join e_lms_course c on c.tenant_id = pc.tenant_id and c.id = pc.course \
         where pc.tenant_id = $1 and pc.parent_id = $2 order by pc.idx",
    )
    .bind(ctx.tenant)
    .bind(path)
    .bind(learner)
    .fetch_all(&mut **tx)
    .await?;
    Ok(found
        .into_iter()
        .map(|(c, t, done, live)| {
            (
                c,
                t,
                if done {
                    State::Completed
                } else if live {
                    State::InProgress
                } else {
                    State::None
                },
            )
        })
        .collect())
}

/// What a learner is enrolled in next on a joined path (the progress row must be locked). Does nothing on a path that
/// is not published, or on a completed progress. Answers `{progress, status, enrolled, already_enrolled, skipped,
/// locked}`. A progress made by the upkeep for someone who never joined (no `joined_at`) is only checked for completion.
pub async fn advance(k: &Kernel, ctx: &Ctx, tx: &mut Tx, progress: &Doc) -> Result<Value> {
    let pid = doc_id(progress)?;
    let learner = s(progress, "learner").ok_or_else(|| Error::internal("path progress without learner"))?.to_lowercase();
    let mut status = s(progress, "status").unwrap_or(ACTIVE).to_string();
    let (mut enrolled, mut already, mut skipped, mut locked) = (vec![], vec![], vec![], vec![]);
    let path_id = id(progress, "path").ok_or_else(|| Error::internal("path progress without path"))?;
    let path = load(k, ctx, tx, "LmsLearningPath", path_id).await?;
    if status == ACTIVE && s(&path, "status") == Some("Published") {
        let list = states(ctx, tx, path_id, &learner).await?;
        if !list.is_empty() && list.iter().all(|c| c.2 == State::Completed) {
            let values = Map::from_iter([("status".to_string(), json!(COMPLETED)), ("completed_at".to_string(), json!(util::ts(util::now())))]);
            k.update_tx(&elevated(ctx), tx, "LmsPathProgress", pid, values, None).await?;
            util::tell(k, ctx, tx, "lms.path_completed", "LmsPathProgress", pid, std::slice::from_ref(&learner), Map::new()).await?;
            status = COMPLETED.into();
        } else if s(progress, "joined_at").is_some() {
            let ordered = b(&path, "ordered");
            let first = list.iter().position(|c| c.2 != State::Completed);
            for (i, (course, title, state)) in list.iter().enumerate() {
                let item = |extra: Value| {
                    let mut v = json!({"course": course, "course_title": title});
                    v.as_object_mut().expect("object").extend(extra.as_object().cloned().unwrap_or_default());
                    v
                };
                if ordered && first.is_some_and(|f| i < f) {
                    continue;
                }
                if ordered && first.is_some_and(|f| i > f) {
                    if *state != State::Completed {
                        locked.push(item(json!({})));
                    }
                    continue;
                }
                // A course the learner already has an enrolment in is answered as `already_enrolled`, as before; one they have
                // none in must pass their own rules.
                if *state == State::None {
                    let doc = load(k, ctx, tx, "LmsCourse", *course).await?;
                    if let Some(why) = enrollment::self_enrol_blocker(k, ctx, tx, &doc, &learner).await? {
                        skipped.push(item(json!({"reason": enrollment::reason(&why)})));
                        continue;
                    }
                }
                match enrollment::try_enroll_with(k, &sys(ctx), tx, *course, &learner, None, Doc::new()).await? {
                    Outcome::Enrolled(e) => enrolled.push(item(json!({"enrollment": e.get("id")}))),
                    Outcome::Already(e) => already.push(item(json!({"enrollment": e}))),
                    Outcome::Refused(why) => skipped.push(item(json!({"reason": why}))),
                }
            }
        }
    }
    Ok(json!({"progress": pid, "status": status, "enrolled": enrolled, "already_enrolled": already, "skipped": skipped, "locked": locked}))
}

/// The learner's Active progress on paths that list `course`, each advanced (the enrolment in `course` has just
/// been completed, in this transaction).
pub async fn advance_for(k: &Kernel, ctx: &Ctx, tx: &mut Tx, learner: &str, course: Uuid) -> Result<()> {
    let due: Vec<Uuid> = sqlx::query_scalar(
        "select p.id from e_lms_path_progress p where p.tenant_id = $1 and p.learner = $2 and p.status = 'Active' \
         and exists (select 1 from e_lms_learning_path__courses c where c.tenant_id = p.tenant_id and c.parent_id = p.path and c.course = $3) \
         order by p.id for update of p",
    )
    .bind(ctx.tenant)
    .bind(learner.to_lowercase())
    .bind(course)
    .fetch_all(&mut **tx)
    .await?;
    for p in due {
        let doc = load_locked(k, ctx, tx, "LmsPathProgress", p).await?;
        advance(k, ctx, tx, &doc).await?;
    }
    Ok(())
}

/// The progress row of `learner` on `path`, made when there is none (the caller holds the advisory lock of the pair).
async fn progress_of(k: &Kernel, ctx: &Ctx, tx: &mut Tx, path: Uuid, learner: &str, name: &str, joined: bool) -> Result<Doc> {
    sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))").bind(format!("lms:path:{}:{path}:{learner}", ctx.tenant)).execute(&mut **tx).await?;
    let found: Option<Uuid> = sqlx::query_scalar("select id from e_lms_path_progress where tenant_id = $1 and path = $2 and learner = $3 for update")
        .bind(ctx.tenant)
        .bind(path)
        .bind(learner)
        .fetch_optional(&mut **tx)
        .await?;
    match found {
        Some(p) => {
            let doc = load_locked(k, ctx, tx, "LmsPathProgress", p).await?;
            if joined && s(&doc, "joined_at").is_none() {
                let at = Map::from_iter([("joined_at".to_string(), json!(util::ts(util::now())))]);
                return k.update_tx(&elevated(ctx), tx, "LmsPathProgress", p, at, None).await;
            }
            Ok(doc)
        }
        None => {
            let mut v = Map::from_iter([
                ("path".to_string(), json!(path.to_string())),
                ("learner".to_string(), json!(learner)),
                ("learner_name".to_string(), json!(name)),
                ("status".to_string(), json!(ACTIVE)),
            ]);
            if joined {
                v.insert("joined_at".into(), json!(util::ts(util::now())));
            }
            k.insert_tx(&elevated(ctx), tx, "LmsPathProgress", v).await
        }
    }
}

/// `lms.lms_learning_path.join`: the caller joins the path once and is enrolled in what they may be enrolled in now.
pub async fn join(hc: &mut HookCtx<'_>, path: &Doc) -> Result<Value> {
    if hc.ctx.user.is_nil() || hc.ctx.email.is_empty() {
        return Err(Error::Forbidden("sign in to join a learning path".into()));
    }
    let me = hc.ctx.email.to_lowercase();
    let name = if hc.ctx.full_name.trim().is_empty() { me.clone() } else { hc.ctx.full_name.clone() };
    let progress = progress_of(hc.kernel, hc.ctx, hc.tx, doc_id(path)?, &me, &name, true).await?;
    advance(hc.kernel, hc.ctx, hc.tx, &progress).await
}

/// The path page for the caller: the courses in order, each with its state and the reason a course is locked.
pub async fn page(k: &Kernel, ctx: &Ctx, tx: &mut Tx, path_id: Uuid) -> Result<Value> {
    let path = match load(k, ctx, tx, "LmsLearningPath", path_id).await {
        Ok(p) if s(&p, "status") == Some("Published") => p,
        Ok(_) | Err(Error::NotFound(_)) => return Err(Error::NotFound("learning path".into())),
        Err(e) => return Err(e),
    };
    let me = ctx.email.to_lowercase();
    let list = states(ctx, tx, path_id, &me).await?;
    let ordered = b(&path, "ordered");
    let first = list.iter().position(|c| c.2 != State::Completed);
    let joined: Option<(Uuid, String, Option<chrono::DateTime<chrono::Utc>>)> = sqlx::query_as(
        "select id, status, completed_at from e_lms_path_progress where tenant_id = $1 and path = $2 and learner = $3 and joined_at is not null",
    )
    .bind(ctx.tenant)
    .bind(path_id)
    .bind(&me)
    .fetch_optional(&mut **tx)
    .await?;
    let mut courses = Vec::new();
    for (i, (course, title, state)) in list.iter().enumerate() {
        let slug: Option<String> =
            sqlx::query_scalar("select slug from e_lms_course where tenant_id = $1 and id = $2").bind(ctx.tenant).bind(course).fetch_one(&mut **tx).await?;
        let (label, reason) = match state {
            State::Completed => ("Completed", None),
            State::InProgress => ("In progress", None),
            State::None => match first.filter(|f| ordered && i > *f) {
                Some(f) => ("Locked", Some(format!("complete {} first", list[f].1))),
                None => {
                    let doc = load(k, ctx, tx, "LmsCourse", *course).await?;
                    match enrollment::self_enrol_blocker(k, ctx, tx, &doc, &me).await? {
                        Some(why) => ("Locked", Some(enrollment::reason(&why))),
                        None => ("Open", None),
                    }
                }
            },
        };
        courses.push(json!({"course": course, "slug": slug, "title": title, "state": label, "reason": reason}));
    }
    Ok(json!({
        "path": {"id": path_id, "title": path.get("title"), "summary": path.get("summary"), "description": path.get("description"), "ordered": ordered},
        "progress": joined.map(|(id, status, at)| json!({"id": id, "status": status, "completed_at": at.map(util::ts)})),
        "courses": courses,
    }))
}

/// Upkeep. First, a learner who holds a live enrolment in a course of a published path and has no progress on it gets
/// one (not joined: it is only ever checked for completion). Then each joined, Active progress that has a course the
/// learner has no enrolment in is advanced again, so a course that was refused (a prerequisite, a payment) is tried
/// when it may be. At most 200 of each a round, each in its own transaction with the row locked.
// ponytail: a round sees the first 200 by id; more than 200 joined learners stuck on a refused course starve the rest until some move.
pub async fn advance_paths(k: &Kernel, ctx: &Ctx) -> Result<usize> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let missing: Vec<(Uuid, String)> = sqlx::query_as(
        "select distinct p.id, e.learner from e_lms_learning_path p \
         join e_lms_learning_path__courses pc on pc.tenant_id = p.tenant_id and pc.parent_id = p.id \
         join e_lms_enrollment e on e.tenant_id = pc.tenant_id and e.course = pc.course \
         where p.tenant_id = $1 and p.status = 'Published' and e.status <> 'Withdrawn' \
         and not exists (select 1 from e_lms_path_progress g where g.tenant_id = p.tenant_id and g.path = p.id and g.learner = e.learner) \
         order by p.id, e.learner limit $2",
    )
    .bind(ctx.tenant)
    .bind(ROUND)
    .fetch_all(&mut *tx)
    .await?;
    let retry: Vec<Uuid> = sqlx::query_scalar(
        "select g.id from e_lms_path_progress g join e_lms_learning_path p on p.tenant_id = g.tenant_id and p.id = g.path \
         where g.tenant_id = $1 and g.status = 'Active' and g.joined_at is not null and p.status = 'Published' \
         and exists (select 1 from e_lms_learning_path__courses pc where pc.tenant_id = g.tenant_id and pc.parent_id = g.path \
           and not exists (select 1 from e_lms_enrollment e where e.tenant_id = pc.tenant_id and e.course = pc.course and e.learner = g.learner)) \
         and (not coalesce(p.ordered, false) or not exists (select 1 from e_lms_learning_path__courses pc join e_lms_enrollment e \
           on e.tenant_id = pc.tenant_id and e.course = pc.course and e.learner = g.learner and e.status = 'Active' \
           where pc.tenant_id = g.tenant_id and pc.parent_id = g.path)) \
         order by g.id limit $2",
    )
    .bind(ctx.tenant)
    .bind(ROUND)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut n = 0;
    for (path, learner) in missing {
        ferrum_kernel::with_retry(|| async {
            let mut tx = k.db.tenant_tx(ctx.tenant).await?;
            let name = util::user(&mut tx, ctx.tenant, &learner).await?.map(|u| u.name()).unwrap_or_else(|| learner.clone());
            let doc = progress_of(k, ctx, &mut tx, path, &learner, &name, false).await?;
            advance(k, ctx, &mut tx, &doc).await?;
            tx.commit().await?;
            Ok(())
        })
        .await?;
        n += 1;
    }
    for p in retry {
        let changed = ferrum_kernel::with_retry(|| async {
            let mut tx = k.db.tenant_tx(ctx.tenant).await?;
            let doc = load_locked(k, ctx, &mut tx, "LmsPathProgress", p).await?;
            let done = advance(k, ctx, &mut tx, &doc).await?;
            tx.commit().await?;
            Ok(done["enrolled"].as_array().map_or(0, Vec::len))
        })
        .await?;
        n += changed;
    }
    Ok(n)
}
