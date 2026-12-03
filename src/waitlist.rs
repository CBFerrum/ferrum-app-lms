//! A cohort's waitlist (LMS-07). A full cohort that keeps a waitlist lets learners join a list instead of refusing
//! them; when a place frees (a withdrawal, a move, a larger capacity, an enrolment deleted) the first person waiting
//! is enrolled in the transaction that freed it, under the cohort's row lock (the lock `check_cohort` counts places
//! under), and told. A person waiting has no enrolment, so no check of "is in the course" can give them lessons.

use crate::enrollment::{self, ACTIVE, COMPLETED, Outcome, uuid_param};
use crate::util::{self, doc_id, elevated, load, load_locked, sys};
use async_trait::async_trait;
use chrono::NaiveDate;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result, Tx};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const WAITING: &str = "Waiting";
const ENROLLED: &str = "Enrolled";
const LEFT: &str = "Left";
/// Most cohorts the upkeep serves in one round.
const ROUND: i64 = 100;

fn set(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}

/// On waitlist entries: kept only by Learn (the course's actions and a place freeing).
pub struct EntryHook;

#[async_trait]
impl DocHook for EntryHook {
    async fn validate(&self, hc: &mut HookCtx<'_>, _doc: &Doc) -> Result<()> {
        if !hc.ctx.is_system {
            return Err(Error::invalid("waitlist entries are kept by Learn: join a cohort's waitlist from the course page"));
        }
        Ok(())
    }
}

/// On courses: the learner's `join_waitlist` and `leave_waitlist`.
pub struct WaitlistHook;

#[async_trait]
impl DocHook for WaitlistHook {
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        if name != "join_waitlist" && name != "leave_waitlist" {
            return Ok(None);
        }
        if hc.ctx.user.is_nil() || hc.ctx.email.is_empty() {
            return Err(Error::Forbidden("sign in to use a waitlist".into()));
        }
        let cohort = uuid_param(params, "cohort")?;
        let me = hc.ctx.email.to_lowercase();
        let out = if name == "join_waitlist" { join(hc, doc, cohort, &me).await? } else { leave(hc, cohort, &me).await? };
        Ok(Some(out))
    }
}

/// The cohort's row, locked: (course, capacity, ends, title, keeps a waitlist).
async fn lock_cohort(tx: &mut Tx, tenant: Uuid, cohort: Uuid) -> Result<Option<(Uuid, i64, NaiveDate, String, bool)>> {
    Ok(sqlx::query_as(
        "select course, coalesce(capacity, 0), end_date, title, coalesce(waitlist, false) from e_lms_cohort where tenant_id = $1 and id = $2 for update",
    )
    .bind(tenant)
    .bind(cohort)
    .fetch_optional(&mut **tx)
    .await?)
}

async fn live(tx: &mut Tx, tenant: Uuid, cohort: Uuid) -> Result<i64> {
    Ok(sqlx::query_scalar("select count(*) from e_lms_enrollment where tenant_id = $1 and cohort = $2 and status <> 'Withdrawn'")
        .bind(tenant)
        .bind(cohort)
        .fetch_one(&mut **tx)
        .await?)
}

/// The learner's latest enrolment in the course: (id, status, cohort).
async fn latest(tx: &mut Tx, tenant: Uuid, course: Uuid, learner: &str) -> Result<Option<(Uuid, String, Option<Uuid>)>> {
    Ok(sqlx::query_as(
        "select id, status, cohort from e_lms_enrollment where tenant_id = $1 and course = $2 and learner = $3 order by coalesce(cycle, 1) desc limit 1",
    )
    .bind(tenant)
    .bind(course)
    .bind(learner)
    .fetch_optional(&mut **tx)
    .await?)
}

/// Where the entry stands in line: 1 is next.
async fn position(tx: &mut Tx, tenant: Uuid, cohort: Uuid, entry: Uuid) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from e_lms_waitlist_entry w, e_lms_waitlist_entry me where w.tenant_id = $1 and w.cohort = $2 and w.status = 'Waiting' \
         and me.tenant_id = $1 and me.id = $3 and (w.joined_at, w.id) <= (me.joined_at, me.id)",
    )
    .bind(tenant)
    .bind(cohort)
    .bind(entry)
    .fetch_one(&mut **tx)
    .await?)
}

async fn join(hc: &mut HookCtx<'_>, course: &Doc, cohort: Uuid, me: &str) -> Result<Value> {
    let (k, ctx) = (hc.kernel, hc.ctx);
    let course_id = doc_id(course)?;
    let (of, capacity, end, title, waitlist) = lock_cohort(hc.tx, ctx.tenant, cohort).await?.ok_or_else(|| Error::field("cohort", "does not exist"))?;
    if of != course_id {
        return Err(Error::field("cohort", "belongs to another course"));
    }
    if !waitlist {
        return Err(Error::field("cohort", "this cohort keeps no waitlist"));
    }
    if end < ctx.today() {
        return Err(Error::field("cohort", format!("{title} ended on {end}")));
    }
    let current = latest(hc.tx, ctx.tenant, course_id, me).await?;
    match &current {
        Some((_, st, _)) if st == COMPLETED => return Err(Error::invalid("you already completed this course")),
        Some((_, st, c)) if st == ACTIVE && *c == Some(cohort) => return Err(Error::invalid("you are in this cohort")),
        _ => {}
    }
    if current.as_ref().is_none_or(|(_, st, _)| st != ACTIVE)
        && let Some(refusal) = enrollment::self_enrol_blocker(k, ctx, hc.tx, course, me).await?
    {
        return Err(refusal);
    }
    if capacity == 0 || live(hc.tx, ctx.tenant, cohort).await? < capacity {
        return Err(Error::Conflict("there is a place: enrol in the cohort".into()));
    }
    let name = if ctx.full_name.trim().is_empty() { me.to_string() } else { ctx.full_name.clone() };
    let found: Option<(Uuid, String)> =
        sqlx::query_as("select id, status from e_lms_waitlist_entry where tenant_id = $1 and cohort = $2 and learner = $3 for update")
            .bind(ctx.tenant)
            .bind(cohort)
            .bind(me)
            .fetch_optional(&mut **hc.tx)
            .await?;
    let entry = match found {
        Some((e, st)) if st == WAITING => e,
        Some((e, _)) => {
            let again = set(&[
                ("status", json!(WAITING)),
                ("joined_at", json!(util::ts(util::now()))),
                ("settled_at", Value::Null),
                ("enrollment", Value::Null),
                ("note", Value::Null),
            ]);
            k.update_tx(&elevated(ctx), hc.tx, "LmsWaitlistEntry", e, again, None).await?;
            e
        }
        None => {
            let v = set(&[
                ("cohort", json!(cohort.to_string())),
                ("course", json!(course_id.to_string())),
                ("learner", json!(me)),
                ("learner_name", json!(name)),
                ("status", json!(WAITING)),
                ("joined_at", json!(util::ts(util::now()))),
            ]);
            doc_id(&k.insert_tx(&elevated(ctx), hc.tx, "LmsWaitlistEntry", v).await?)?
        }
    };
    let place = position(hc.tx, ctx.tenant, cohort, entry).await?;
    Ok(json!({"entry": entry, "position": place}))
}

async fn leave(hc: &mut HookCtx<'_>, cohort: Uuid, me: &str) -> Result<Value> {
    let (k, ctx) = (hc.kernel, hc.ctx);
    let found: Option<Uuid> =
        sqlx::query_scalar("select id from e_lms_waitlist_entry where tenant_id = $1 and cohort = $2 and learner = $3 and status = 'Waiting' for update")
            .bind(ctx.tenant)
            .bind(cohort)
            .bind(me)
            .fetch_optional(&mut **hc.tx)
            .await?;
    let Some(entry) = found else { return Ok(json!({"left": false})) };
    k.update_tx(&elevated(ctx), hc.tx, "LmsWaitlistEntry", entry, set(&[("status", json!(LEFT)), ("settled_at", json!(util::ts(util::now())))]), None).await?;
    Ok(json!({"left": true}))
}

/// Gives the places a cohort has free to the people waiting, first come first served (the caller's transaction; the
/// cohort's row is locked here). Each one still meets the learner's own enrolment rules: someone who no longer does is
/// taken off the list with the reason. Answers how many were enrolled.
pub async fn promote(k: &Kernel, ctx: &Ctx, tx: &mut Tx, cohort: Uuid) -> Result<usize> {
    let Some((course_id, capacity, _, title, _)) = lock_cohort(tx, ctx.tenant, cohort).await? else { return Ok(0) };
    let mut free = if capacity > 0 { capacity - live(tx, ctx.tenant, cohort).await? } else { i64::MAX };
    let mut made = 0;
    while free > 0 {
        let next: Option<(Uuid, String)> = sqlx::query_as(
            "select id, learner from e_lms_waitlist_entry where tenant_id = $1 and cohort = $2 and status = 'Waiting' order by joined_at, id limit 1 for update",
        )
        .bind(ctx.tenant)
        .bind(cohort)
        .fetch_optional(&mut **tx)
        .await?;
        let Some((entry, learner)) = next else { break };
        let course = load(k, ctx, tx, "LmsCourse", course_id).await?;
        let placed = place(k, ctx, tx, &course, cohort, &learner).await?;
        let mut values = set(&[("settled_at", json!(util::ts(util::now())))]);
        match &placed {
            Placed::Took(e) | Placed::Already(e) => {
                values.insert("status".into(), json!(ENROLLED));
                values.insert("enrollment".into(), json!(e.to_string()));
            }
            Placed::Left(why) => {
                values.insert("status".into(), json!(LEFT));
                values.insert("note".into(), json!(util::cut(why, 300)));
            }
        }
        k.update_tx(&elevated(ctx), tx, "LmsWaitlistEntry", entry, values, None).await?;
        if let Placed::Took(_) = placed {
            free -= 1;
            made += 1;
            let mut v = Map::new();
            v.insert("course_title".into(), course.get("title").cloned().unwrap_or(Value::Null));
            v.insert("cohort_title".into(), json!(title));
            util::tell(k, ctx, tx, "lms.waitlist_place", "LmsWaitlistEntry", entry, std::slice::from_ref(&learner), v).await?;
        }
    }
    Ok(made)
}

/// What became of the person at the head of the list.
enum Placed {
    /// Enrolled in the cohort: a place was used.
    Took(Uuid),
    /// Already in the cohort: no place used.
    Already(Uuid),
    /// Taken off the list, with the reason.
    Left(String),
}

async fn place(k: &Kernel, ctx: &Ctx, tx: &mut Tx, course: &Doc, cohort: Uuid, learner: &str) -> Result<Placed> {
    let left = |why: &str| Ok(Placed::Left(why.to_string()));
    if util::user(tx, ctx.tenant, learner).await?.is_none() {
        return left("no longer an active user");
    }
    let course_id = doc_id(course)?;
    match latest(tx, ctx.tenant, course_id, learner).await? {
        Some((_, st, _)) if st == COMPLETED => left("already completed the course"),
        Some((e, st, c)) if st == ACTIVE => {
            if c == Some(cohort) {
                return Ok(Placed::Already(e));
            }
            k.set_values_tx(&sys(ctx), tx, "LmsEnrollment", e, set(&[("cohort", json!(cohort.to_string()))])).await?;
            Ok(Placed::Took(e))
        }
        Some((e, _, _)) => {
            // Withdrawn: back in, as `reactivate` does it.
            if let Some(refusal) = enrollment::self_enrol_blocker(k, ctx, tx, course, learner).await? {
                return left(&enrollment::reason(&refusal));
            }
            k.update_tx(&elevated(ctx), tx, "LmsEnrollment", e, set(&[("status", json!(ACTIVE)), ("cohort", json!(cohort.to_string()))]), None).await?;
            let fresh = load_locked(k, ctx, tx, "LmsEnrollment", e).await?;
            enrollment::refresh(k, ctx, tx, &fresh, None).await?;
            Ok(Placed::Took(e))
        }
        None => {
            if let Some(refusal) = enrollment::self_enrol_blocker(k, ctx, tx, course, learner).await? {
                return left(&enrollment::reason(&refusal));
            }
            match enrollment::try_enroll_with(k, &sys(ctx), tx, course_id, learner, Some(cohort), Doc::new()).await? {
                Outcome::Enrolled(e) => Ok(Placed::Took(doc_id(&e)?)),
                Outcome::Already(v) => match v.get("id").and_then(Value::as_str).and_then(|i| i.parse().ok()) {
                    Some(e) => Ok(Placed::Already(e)),
                    None => left("could not be enrolled"),
                },
                Outcome::Refused(why) => left(&why),
            }
        }
    }
}

/// Upkeep: cohorts with someone waiting and room for them, at most 100 a round, each in its own transaction (what no
/// hook sees: an enrolment a manager deleted).
pub async fn promote_all(k: &Kernel, ctx: &Ctx) -> Result<usize> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let due: Vec<Uuid> = sqlx::query_scalar(
        "select c.id from e_lms_cohort c where c.tenant_id = $1 and exists (select 1 from e_lms_waitlist_entry w where w.tenant_id = c.tenant_id \
         and w.cohort = c.id and w.status = 'Waiting') and (coalesce(c.capacity, 0) = 0 or c.capacity > (select count(*) from e_lms_enrollment e \
         where e.tenant_id = c.tenant_id and e.cohort = c.id and e.status <> 'Withdrawn')) order by c.id limit $2",
    )
    .bind(ctx.tenant)
    .bind(ROUND)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut n = 0;
    for cohort in due {
        n += ferrum_kernel::with_retry(|| async {
            let mut tx = k.db.tenant_tx(ctx.tenant).await?;
            let made = promote(k, ctx, &mut tx, cohort).await?;
            tx.commit().await?;
            Ok(made)
        })
        .await?;
    }
    Ok(n)
}

/// How many wait for each cohort, and the caller's own place on each list: for the course page.
pub async fn standing(ctx: &Ctx, tx: &mut Tx, cohorts: &[Uuid]) -> Result<std::collections::HashMap<Uuid, (i64, Option<(Uuid, i64)>)>> {
    let mut out = std::collections::HashMap::new();
    if cohorts.is_empty() {
        return Ok(out);
    }
    let counts: Vec<(Uuid, i64)> =
        sqlx::query_as("select cohort, count(*) from e_lms_waitlist_entry where tenant_id = $1 and cohort = any($2) and status = 'Waiting' group by cohort")
            .bind(ctx.tenant)
            .bind(cohorts)
            .fetch_all(&mut **tx)
            .await?;
    for (c, n) in counts {
        out.insert(c, (n, None));
    }
    if !ctx.email.is_empty() {
        let mine: Vec<(Uuid, Uuid)> =
            sqlx::query_as("select cohort, id from e_lms_waitlist_entry where tenant_id = $1 and cohort = any($2) and learner = $3 and status = 'Waiting'")
                .bind(ctx.tenant)
                .bind(cohorts)
                .bind(ctx.email.to_lowercase())
                .fetch_all(&mut **tx)
                .await?;
        for (c, e) in mine {
            let place = position(tx, ctx.tenant, c, e).await?;
            out.entry(c).or_insert((0, None)).1 = Some((e, place));
        }
    }
    Ok(out)
}

/// Whether someone waits for the cohort (a self-enrolment must not pass them).
pub async fn anyone_waiting(tx: &mut Tx, tenant: Uuid, cohort: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar("select exists(select 1 from e_lms_waitlist_entry where tenant_id = $1 and cohort = $2 and status = 'Waiting')")
        .bind(tenant)
        .bind(cohort)
        .fetch_one(&mut **tx)
        .await?)
}
