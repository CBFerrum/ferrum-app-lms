//! Group assignments (LMS-05, second half). An instructor puts a course's learners into groups for an assignment; any
//! member hands in for the group and, while that work waits for a grade, no other member can hand in another. When the
//! group's work is graded every other member gets a submission of their own that copies the result (`copied_from`
//! points at the group's), so the gradebook, completion and the learner's page work unchanged.

use crate::assignment::{GRADED, NEEDS_REVISION};
use crate::enrollment;
use crate::util::{self, authored_course, b, doc_id, elevated, id, load, rows, s};
use async_trait::async_trait;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, FieldError, HookCtx, Kernel, Result, Tx};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const MAX_MEMBERS: usize = 50;

/// On assignment groups: kept by the course's instructors.
pub struct GroupHook;

#[async_trait]
impl DocHook for GroupHook {
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if let Some(a) = id(doc, "assignment")
            && let Ok(assignment) = load(hc.kernel, hc.ctx, hc.tx, "LmsAssignment", a).await
            && let Some(course) = assignment.get("course")
        {
            doc.insert("course".into(), course.clone());
        }
        // Addresses in lower case, each once.
        let mut seen = std::collections::HashSet::new();
        let members: Vec<Value> = rows(doc, "members")
            .into_iter()
            .filter_map(|mut m| {
                let email = s(&m, "learner")?.trim().to_lowercase();
                m.insert("learner".into(), json!(email));
                seen.insert(email).then_some(Value::Object(m))
            })
            .collect();
        if doc.contains_key("members") {
            doc.insert("members".into(), Value::Array(members));
        }
        util::people_rows(hc.tx, hc.ctx.tenant, doc, "members", "learner", "learner_name").await
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let (Some(assignment), Some(course)) = (id(doc, "assignment"), id(doc, "course")) else { return Ok(()) };
        authored_course(hc.kernel, hc.ctx, hc.tx, course).await?;
        let a = load(hc.kernel, hc.ctx, hc.tx, "LmsAssignment", assignment).await?;
        if !b(&a, "group_work") {
            return Err(Error::field("assignment", "is not group work: tick Group Work on it first"));
        }
        let members = rows(doc, "members");
        if members.is_empty() || members.len() > MAX_MEMBERS {
            return Err(Error::field("members", format!("a group has 1 to {MAX_MEMBERS} members")));
        }
        let emails: Vec<String> = members.iter().filter_map(|m| s(m, "learner")).map(str::to_lowercase).collect();
        let enrolled: Vec<String> = sqlx::query_scalar(
            "select distinct learner from e_lms_enrollment where tenant_id = $1 and course = $2 and learner = any($3) and status <> 'Withdrawn'",
        )
        .bind(hc.ctx.tenant)
        .bind(course)
        .bind(&emails)
        .fetch_all(&mut **hc.tx)
        .await?;
        let mut errors: Vec<FieldError> = members
            .iter()
            .enumerate()
            .filter(|(_, m)| !enrolled.contains(&s(m, "learner").unwrap_or_default().to_lowercase()))
            .map(|(i, _)| FieldError::new("learner", "is not enrolled in this course").in_row("members", i))
            .collect();
        if !errors.is_empty() {
            return Err(Error::Validation(errors));
        }
        // The check and the save are one step per assignment: two groups cannot both take the same learner.
        sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("lms:groups:{}:{assignment}", hc.ctx.tenant))
            .execute(&mut **hc.tx)
            .await?;
        let taken: Vec<(String, String)> = sqlx::query_as(
            "select lower(m.learner), g.group_name from e_lms_assignment_group g join e_lms_assignment_group__members m \
             on m.tenant_id = g.tenant_id and m.parent_id = g.id where g.tenant_id = $1 and g.assignment = $2 and g.id is distinct from $3 \
             and lower(m.learner) = any($4)",
        )
        .bind(hc.ctx.tenant)
        .bind(assignment)
        .bind(id(doc, "id"))
        .bind(&emails)
        .fetch_all(&mut **hc.tx)
        .await?;
        for (i, m) in members.iter().enumerate() {
            if let Some((_, group)) = taken.iter().find(|t| t.0 == s(m, "learner").unwrap_or_default().to_lowercase()) {
                errors.push(FieldError::new("learner", format!("is already in the group {group} for this assignment")).in_row("members", i));
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(Error::Validation(errors)) }
    }

    async fn before_delete(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if let Some(course) = id(doc, "course") {
            authored_course(hc.kernel, hc.ctx, hc.tx, course).await?;
        }
        let handed: bool = sqlx::query_scalar("select exists(select 1 from e_lms_assignment_submission where tenant_id = $1 and \"group\" = $2)")
            .bind(hc.ctx.tenant)
            .bind(doc_id(doc)?)
            .fetch_one(&mut **hc.tx)
            .await?;
        if handed {
            return Err(Error::invalid("this group has handed in: its work and grades stay with it"));
        }
        Ok(())
    }
}

/// The learner's group for the assignment, its earlier work and who handed it in.
pub struct Standing {
    pub id: Uuid,
    pub name: String,
    pub members: Vec<String>,
    /// The group's own submissions, oldest first: (number, status, passed).
    pub prev: Vec<(i64, String, bool)>,
    /// The latest of them: (status, who handed in (address), their name).
    pub last: Option<(String, String, Option<String>)>,
}

pub async fn standing(tx: &mut Tx, tenant: Uuid, assignment: Uuid, learner: &str) -> Result<Option<Standing>> {
    let found: Option<(Uuid, String)> = sqlx::query_as(
        "select g.id, g.group_name from e_lms_assignment_group g join e_lms_assignment_group__members m on m.tenant_id = g.tenant_id and m.parent_id = g.id \
         where g.tenant_id = $1 and g.assignment = $2 and lower(m.learner) = lower($3) limit 1",
    )
    .bind(tenant)
    .bind(assignment)
    .bind(learner)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((gid, name)) = found else { return Ok(None) };
    let members: Vec<String> =
        sqlx::query_scalar("select coalesce(learner_name, learner) from e_lms_assignment_group__members where tenant_id = $1 and parent_id = $2 order by idx")
            .bind(tenant)
            .bind(gid)
            .fetch_all(&mut **tx)
            .await?;
    let own: Vec<(i64, String, bool, String, Option<String>)> = sqlx::query_as(
        "select submission_no, status, passed, learner, learner_name from e_lms_assignment_submission where tenant_id = $1 and \"group\" = $2 and copied_from is null \
         order by submitted_at, id",
    )
    .bind(tenant)
    .bind(gid)
    .fetch_all(&mut **tx)
    .await?;
    let last = own.last().map(|r| (r.1.clone(), r.3.clone(), r.4.clone()));
    Ok(Some(Standing { id: gid, name, members, prev: own.into_iter().map(|r| (r.0, r.1, r.2)).collect(), last }))
}

/// A group's work was graded: every other member gets a submission of their own with the same result (made, or on a
/// regrade updated), their gradebook and lesson progress follow, and they are told.
pub async fn copy_grade(k: &Kernel, ctx: &Ctx, tx: &mut Tx, graded: &Doc, assignment: &Doc, course: &Doc) -> Result<()> {
    let (Some(group), None) = (id(graded, "group"), id(graded, "copied_from")) else { return Ok(()) };
    let me = doc_id(graded)?;
    let author = s(graded, "learner").unwrap_or_default().to_lowercase();
    let members: Vec<String> =
        sqlx::query_scalar("select lower(learner) from e_lms_assignment_group__members where tenant_id = $1 and parent_id = $2 order by idx")
            .bind(ctx.tenant)
            .bind(group)
            .fetch_all(&mut **tx)
            .await?;
    // Their live enrolments, locked in one order.
    let mut live: Vec<(Uuid, String, Option<String>)> = sqlx::query_as(
        "select distinct on (learner) id, learner, learner_name from e_lms_enrollment where tenant_id = $1 and course = $2 and learner = any($3) and status <> 'Withdrawn' \
         order by learner, coalesce(cycle, 1) desc",
    )
    .bind(ctx.tenant)
    .bind(doc_id(course)?)
    .bind(members.iter().filter(|m| **m != author).cloned().collect::<Vec<_>>())
    .fetch_all(&mut **tx)
    .await?;
    live.sort_by_key(|e| e.0);
    let passed = graded.get("passed").and_then(Value::as_bool).unwrap_or(false);
    let lessons: Vec<Uuid> = sqlx::query_scalar("select id from e_lms_lesson where tenant_id = $1 and assignment = $2 and course = $3")
        .bind(ctx.tenant)
        .bind(doc_id(assignment)?)
        .bind(doc_id(course)?)
        .fetch_all(&mut **tx)
        .await?;
    let grade_fields = ["status", "score", "max_score", "passed", "feedback", "rubric_result", "graded_by", "graded_at"];
    for (enrollment, learner, name) in live {
        sqlx::query("select 1 from e_lms_enrollment where tenant_id = $1 and id = $2 for update").bind(ctx.tenant).bind(enrollment).execute(&mut **tx).await?;
        let copy: Option<Uuid> = sqlx::query_scalar("select id from e_lms_assignment_submission where tenant_id = $1 and copied_from = $2 and enrollment = $3")
            .bind(ctx.tenant)
            .bind(me)
            .bind(enrollment)
            .fetch_optional(&mut **tx)
            .await?;
        let mut v = Map::new();
        for f in grade_fields {
            v.insert(f.into(), graded.get(f).cloned().unwrap_or(Value::Null));
        }
        let copy = match copy {
            Some(c) => {
                k.update_tx(&elevated(ctx), tx, "LmsAssignmentSubmission", c, v, None).await?;
                c
            }
            None => {
                let next: i64 = sqlx::query_scalar(
                    "select coalesce(max(submission_no), 0) + 1 from e_lms_assignment_submission where tenant_id = $1 and assignment = $2 and enrollment = $3",
                )
                .bind(ctx.tenant)
                .bind(doc_id(assignment)?)
                .bind(enrollment)
                .fetch_one(&mut **tx)
                .await?;
                for (f, val) in [
                    ("assignment", json!(doc_id(assignment)?.to_string())),
                    ("course", json!(doc_id(course)?.to_string())),
                    ("enrollment", json!(enrollment.to_string())),
                    ("learner", json!(learner)),
                    ("learner_name", name.clone().map_or(json!(learner), Value::String)),
                    ("submission_no", json!(next)),
                    ("submitted_at", graded.get("submitted_at").cloned().unwrap_or(Value::Null)),
                    ("due_date", graded.get("due_date").cloned().unwrap_or(Value::Null)),
                    ("late", graded.get("late").cloned().unwrap_or(json!(false))),
                    ("group", json!(group.to_string())),
                    ("copied_from", json!(me.to_string())),
                ] {
                    v.insert(f.into(), val);
                }
                doc_id(&k.insert_tx(&elevated(ctx), tx, "LmsAssignmentSubmission", v).await?)?
            }
        };
        crate::gradebook::changed(k, ctx, tx, enrollment).await?;
        if passed {
            for lesson in &lessons {
                enrollment::record_result(k, ctx, tx, enrollment, *lesson, "Assignment").await?;
            }
        }
        if s(graded, "status") == Some(GRADED) || s(graded, "status") == Some(NEEDS_REVISION) {
            let mut values = Map::new();
            values.insert("course_title".into(), course.get("title").cloned().unwrap_or(Value::Null));
            util::tell(k, ctx, tx, "lms.group_work_graded", "LmsAssignmentSubmission", copy, std::slice::from_ref(&learner), values).await?;
        }
    }
    Ok(())
}
