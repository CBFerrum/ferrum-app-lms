//! Peer review of assignments (LMS-05). An assignment may ask for N reviews of each submission; its instructors run
//! `assign_reviews`, which gives every learner who handed in other learners' work to review (the least loaded reviewer
//! first, never their own, a rerun adds only what is missing). A reviewer reads the work through Learn's routes (they
//! have no right on submissions) and reviews it once with `review`. Reviews inform the instructor's grade; they never
//! change a score, a pass or the gradebook.

use crate::util::{self, authored_course, doc_id, elevated, id, int, load, s, same_email};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ferrum_domain::util::money;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

const ASSIGNED: &str = "Assigned";
const DONE: &str = "Done";
const MAX_COMMENT: usize = 20_000;

/// `assign_reviews`, on assignments: gives each submission its reviewers.
pub async fn assign(k: &Kernel, ctx: &Ctx, tx: &mut Tx, assignment: &Doc) -> Result<Value> {
    let course = authored_course(k, ctx, tx, id(assignment, "course").unwrap_or_default()).await?;
    let asked = int(assignment, "peer_reviews");
    if asked < 1 {
        return Err(Error::invalid("this assignment asks for no peer reviews"));
    }
    let aid = doc_id(assignment)?;
    // The latest live submission of each enrolment that is not withdrawn, in the order they were handed in.
    let mut work: Vec<(Uuid, String, Option<String>, DateTime<Utc>, Option<Uuid>)> = sqlx::query_as(
        "select distinct on (s.enrollment) s.id, s.learner, s.learner_name, s.submitted_at, s.\"group\" from e_lms_assignment_submission s \
         join e_lms_enrollment e on e.tenant_id = s.tenant_id and e.id = s.enrollment \
         where s.tenant_id = $1 and s.assignment = $2 and e.status <> 'Withdrawn' and s.status in ('Submitted', 'Graded') and s.copied_from is null \
         order by s.enrollment, s.submission_no desc",
    )
    .bind(ctx.tenant)
    .bind(aid)
    .fetch_all(&mut **tx)
    .await?;
    work.sort_by_key(|w| (w.3, w.0));
    if work.len() < 2 {
        return Ok(json!({"assigned": 0, "submissions": work.len(), "short": work.len()}));
    }
    let want = (asked as usize).min(work.len() - 1);
    let existing: Vec<(Uuid, String)> = sqlx::query_as("select submission, reviewer from e_lms_peer_review where tenant_id = $1 and assignment = $2")
        .bind(ctx.tenant)
        .bind(aid)
        .fetch_all(&mut **tx)
        .await?;
    let mut have: HashMap<Uuid, Vec<String>> = HashMap::new();
    let mut load_of: HashMap<String, i64> = HashMap::new();
    for (sub, reviewer) in existing {
        *load_of.entry(reviewer.clone()).or_default() += 1;
        have.entry(sub).or_default().push(reviewer);
    }
    // A group's work is reviewed by no one in the group.
    let groups: Vec<Uuid> = work.iter().filter_map(|w| w.4).collect();
    let teams: Vec<(Uuid, String)> = if groups.is_empty() {
        vec![]
    } else {
        sqlx::query_as("select parent_id, lower(learner) from e_lms_assignment_group__members where tenant_id = $1 and parent_id = any($2)")
            .bind(ctx.tenant)
            .bind(&groups)
            .fetch_all(&mut **tx)
            .await?
    };
    let authors: Vec<(String, Option<String>)> = work.iter().map(|w| (w.1.clone(), w.2.clone())).collect();
    let mut made: Vec<(Uuid, String)> = Vec::new();
    for (at, (sub, author, _, _, group)) in work.iter().enumerate() {
        while have.get(sub).map_or(0, Vec::len) < want {
            let taken: HashSet<&String> = have.get(sub).into_iter().flatten().collect();
            // The least loaded other author first; ties go to the next one round the ring from this author, so a first run spreads evenly.
            let pick = authors
                .iter()
                .enumerate()
                .filter(|(_, (a, _))| a != author && !taken.contains(a) && !group.is_some_and(|g| teams.iter().any(|t| t.0 == g && t.1 == a.to_lowercase())))
                .min_by_key(|(j, (a, _))| (load_of.get(a).copied().unwrap_or(0), (*j + authors.len() - at) % authors.len()));
            let Some((_, (reviewer, name))) = pick else { break };
            let (reviewer, name) = (reviewer.clone(), name.clone());
            let v = Map::from_iter([
                ("submission".to_string(), json!(sub.to_string())),
                ("assignment".to_string(), json!(aid.to_string())),
                ("course".to_string(), json!(doc_id(&course)?.to_string())),
                ("reviewer".to_string(), json!(reviewer)),
                ("reviewer_name".to_string(), json!(name.unwrap_or_else(|| reviewer.clone()))),
                ("status".to_string(), json!(ASSIGNED)),
                ("assigned_at".to_string(), json!(util::ts(util::now()))),
            ]);
            let review = k.insert_tx(&elevated(ctx), tx, "LmsPeerReview", v).await?;
            made.push((doc_id(&review)?, reviewer.clone()));
            *load_of.entry(reviewer.clone()).or_default() += 1;
            have.entry(*sub).or_default().push(reviewer);
        }
    }
    // Each new reviewer is told once, about their first new review.
    let mut told = HashSet::new();
    for (review, reviewer) in &made {
        if told.insert(reviewer.clone()) {
            let mut values = Map::new();
            values.insert("course_title".into(), course.get("title").cloned().unwrap_or(Value::Null));
            util::tell(k, ctx, tx, "lms.peer_review_assigned", "LmsPeerReview", *review, std::slice::from_ref(reviewer), values).await?;
        }
    }
    let short = work.iter().filter(|w| have.get(&w.0).map_or(0, Vec::len) < asked as usize).count();
    Ok(json!({"assigned": made.len(), "submissions": work.len(), "short": short}))
}

/// On peer reviews: written only by Learn; the reviewer's `review` action.
pub struct PeerReviewHook;

#[async_trait]
impl DocHook for PeerReviewHook {
    async fn validate(&self, hc: &mut HookCtx<'_>, _doc: &Doc) -> Result<()> {
        if !hc.ctx.is_system {
            return Err(Error::invalid("peer reviews are given by the assignment's Assign Peer Reviews action and done with Review"));
        }
        Ok(())
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        if name != "review" {
            return Ok(None);
        }
        let (k, ctx) = (hc.kernel, hc.ctx);
        if !same_email(s(doc, "reviewer").unwrap_or_default(), &ctx.email) {
            return Err(Error::Forbidden("only the reviewer can review this work".into()));
        }
        if s(doc, "status") != Some(ASSIGNED) {
            return Err(Error::invalid("this review is done and cannot be changed"));
        }
        let comment = params.get("comment").and_then(Value::as_str).map(str::trim).unwrap_or_default();
        if comment.is_empty() {
            return Err(Error::field("comment", "is required"));
        }
        if comment.chars().count() > MAX_COMMENT {
            return Err(Error::field("comment", format!("at most {MAX_COMMENT} characters")));
        }
        let assignment = load(k, ctx, hc.tx, "LmsAssignment", id(doc, "assignment").unwrap_or_default()).await?;
        let max = util::d(&assignment, "max_score");
        let chosen = params.get("rubric").filter(|v| !v.is_null() && v.as_str().is_none_or(|t| !t.trim().is_empty()));
        let given = params.get("score").filter(|v| !v.is_null() && v.as_str().is_none_or(|t| !t.trim().is_empty()));
        let (score, filled) = match (id(&assignment, "rubric"), chosen) {
            (Some(rubric), Some(levels)) => {
                if given.is_some() {
                    return Err(Error::field("score", "is the rubric's: choose its levels instead"));
                }
                let (filled, points) = crate::quiz::fill(k, ctx, hc.tx, rubric, levels, max).await?;
                (Some(points), filled)
            }
            (Some(_), None) => return Err(Error::field("rubric", "choose a level of each criterion")),
            (None, Some(_)) => return Err(Error::field("rubric", "this assignment has no rubric")),
            (None, None) => {
                let score = match given {
                    Some(v) => Some(crate::grading::parse_number(v).ok_or_else(|| Error::field("score", "is not a number"))?),
                    None => None,
                };
                (score, Value::Null)
            }
        };
        if let Some(sc) = score
            && (sc < Decimal::ZERO || sc > max)
        {
            return Err(Error::field("score", format!("must be between 0 and {}", max.normalize())));
        }
        let patch = Map::from_iter([
            ("status".to_string(), json!(DONE)),
            ("score".to_string(), score.map_or(Value::Null, money)),
            ("rubric_result".to_string(), filled),
            ("comment".to_string(), json!(comment)),
            ("done_at".to_string(), json!(util::ts(util::now()))),
        ]);
        k.update_tx(&elevated(ctx), hc.tx, "LmsPeerReview", doc_id(doc)?, patch, None).await?;
        Ok(Some(json!({"status": DONE, "score": score.map(money)})))
    }
}

/// The caller's reviews, Assigned first.
pub async fn mine(ctx: &Ctx, tx: &mut Tx) -> Result<Value> {
    let found: Vec<(Uuid, String, Option<DateTime<Utc>>, Option<String>, Option<String>, Option<Uuid>, Option<String>)> = sqlx::query_as(
        "select r.id, r.status, r.done_at, c.slug, c.title, a.id, a.title from e_lms_peer_review r \
         left join e_lms_course c on c.tenant_id = r.tenant_id and c.id = r.course \
         left join e_lms_assignment a on a.tenant_id = r.tenant_id and a.id = r.assignment \
         where r.tenant_id = $1 and r.reviewer = $2 order by (r.status = 'Assigned') desc, r.assigned_at desc, r.id limit 200",
    )
    .bind(ctx.tenant)
    .bind(ctx.email.to_lowercase())
    .fetch_all(&mut **tx)
    .await?;
    let list: Vec<Value> = found
        .into_iter()
        .map(|(id, status, done, slug, ctitle, aid, atitle)| {
            json!({"id": id, "status": status, "done_at": done.map(util::ts), "course": {"slug": slug, "title": ctitle}, "assignment": {"id": aid, "title": atitle}})
        })
        .collect();
    Ok(json!({"reviews": list}))
}

/// A review the caller was given and the work it is about; anything else reads as not found. The submission's document
/// comes with it, for the file route.
pub async fn work(k: &Kernel, ctx: &Ctx, tx: &mut Tx, review: Uuid) -> Result<(Value, Doc)> {
    let r = match load(k, ctx, tx, "LmsPeerReview", review).await {
        Ok(r) if same_email(s(&r, "reviewer").unwrap_or_default(), &ctx.email) => r,
        Ok(_) | Err(Error::NotFound(_)) => return Err(Error::NotFound("review".into())),
        Err(e) => return Err(e),
    };
    let sub = load(k, ctx, tx, "LmsAssignmentSubmission", id(&r, "submission").ok_or_else(|| Error::internal("review without submission"))?).await?;
    let a = load(k, ctx, tx, "LmsAssignment", id(&r, "assignment").unwrap_or_default()).await?;
    let rubric = match id(&a, "rubric") {
        Some(rid) => {
            let x = load(k, ctx, tx, "LmsRubric", rid).await?;
            json!({"title": x.get("title"), "criteria": x.get("criteria"), "levels": x.get("levels"), "max_points": x.get("max_points")})
        }
        None => Value::Null,
    };
    let anonymous = util::b(&a, "peer_anonymous");
    let rid = doc_id(&r)?;
    let page = json!({
        "review": {"id": rid, "status": r.get("status"), "score": r.get("score"), "comment": r.get("comment"), "rubric_result": r.get("rubric_result")},
        "assignment": {"title": a.get("title"), "instructions": a.get("instructions"), "max_score": a.get("max_score"), "rubric": rubric},
        "work": {
            "answer": sub.get("answer"),
            "file": s(&sub, "attachment").map(|_| format!("/api/app/lms/reviews/{rid}/file")),
            "author_name": if anonymous { Value::Null } else { sub.get("learner_name").cloned().unwrap_or(Value::Null) },
        },
    });
    Ok((page, sub))
}

/// What a learner is shown of the reviews of one submission: how many were asked and done, and, once the instructor has
/// graded it (or sent it back), each finished review, with the reviewer's name unless the assignment is anonymous.
pub async fn shown(ctx: &Ctx, tx: &mut Tx, assignment: &Doc, submissions: &[(Uuid, String)]) -> Result<HashMap<Uuid, Value>> {
    let mut out = HashMap::new();
    let asked = int(assignment, "peer_reviews");
    if asked < 1 || submissions.is_empty() {
        return Ok(out);
    }
    let ids: Vec<Uuid> = submissions.iter().map(|x| x.0).collect();
    let rows: Vec<(Uuid, String, Option<Decimal>, Option<String>, Option<Value>, Option<String>)> = sqlx::query_as(
        "select submission, status, score, comment, rubric_result, reviewer_name from e_lms_peer_review where tenant_id = $1 and submission = any($2) order by done_at, id",
    )
    .bind(ctx.tenant)
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;
    let anonymous = util::b(assignment, "peer_anonymous");
    for (sub, status) in submissions {
        let mine: Vec<_> = rows.iter().filter(|r| r.0 == *sub && r.1 == DONE).collect();
        let released = status != crate::assignment::SUBMITTED;
        let list: Vec<Value> = if released {
            mine.iter()
                .map(|r| json!({"score": r.2.map(money), "comment": r.3, "rubric_result": r.4, "reviewer_name": if anonymous { None } else { r.5.clone() }}))
                .collect()
        } else {
            vec![]
        };
        out.insert(*sub, json!({"asked": asked, "done": mine.len(), "shown": list}));
    }
    Ok(out)
}
