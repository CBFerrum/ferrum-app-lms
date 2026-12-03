//! Course evaluations through Forms (S11-C8): a learner who completes a course is asked once to evaluate it, by the
//! published survey the course names (else the one Learn Settings name), and the course keeps how many answered and the
//! average score. Forms is asked through its own operation (`uses` in the connector package `lms_forms`, `Kernel::call_tx`,
//! in the completion's transaction); Learn reads no Forms table. Without the connector, or while no survey is named, a
//! course completes as before, and a survey Forms refuses (not published, absent, no right) never stops a completion.
//!
//! One invitation per completion: the key is the enrolment and its cycle, so a recertification is asked again and the
//! same completion asked twice is asked once.

use crate::util::{d, doc_id, id, s, sys};
use async_trait::async_trait;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::outbox::Event;
use ferrum_kernel::{Ctx, Doc, Error, EventSink, Kernel, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::str::FromStr;
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "lms_forms";
/// Forms' operation the connector uses, declared in its package with the versions it was built for.
pub(crate) const SEND_SURVEY: &str = "forms.form.send_survey";

/// Asks the learner of the just-completed `enrollment` to evaluate its course (called in the completion's transaction).
pub(crate) async fn ask(k: &Kernel, ctx: &Ctx, tx: &mut Tx, enrollment: &Doc) -> Result<()> {
    if !ctx.schema.packages.iter().any(|p| p == PACKAGE) {
        return Ok(());
    }
    let sctx = sys(ctx);
    let Some(course) = id(enrollment, "course") else { return Ok(()) };
    let course = k.get_tx(&sctx, tx, "LmsCourse", course, false).await?;
    let form = match id(&course, "lfrm_evaluation_form") {
        Some(f) => Some(f),
        None => k.find_tx(&sctx, tx, "LmsSettings", &[], None, 1).await?.first().and_then(|st| id(st, "lfrm_evaluation_form")),
    };
    let Some(form) = form else { return Ok(()) };
    let me = doc_id(enrollment)?;
    let cycle = enrollment.get("cycle").and_then(Value::as_i64).filter(|c| *c > 0).unwrap_or(1);
    let key = format!("course-evaluation:{me}:{cycle}");
    let learner = s(enrollment, "learner").unwrap_or_default();
    let params = json!({"event_key": key, "recipient_email": learner, "recipient_name": s(enrollment, "learner_name").unwrap_or(learner),
                        "subject_entity": "LmsEnrollment", "subject_id": me.to_string()});
    let inv = Invocation::new(SEND_SURVEY, json!({"id": form.to_string(), "params": params})).key(key);
    match k.call_tx(&crate::keys::handle(k)?, &sctx, tx, &inv).await {
        Ok(_) => Ok(()),
        // A refusal (Forms absent or older, the survey not published, no right granted) leaves the call's own writes out and
        // the completion as it is; the log says why.
        Err(e) if !e.is_retryable() => {
            tracing::warn!(enrollment = %me, "the course evaluation was not sent: {e}");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Keeps the score of an answered evaluation: on the enrolment (its latest revision only) and in the course's count and
/// average. Locks the enrolment, then the course, as everywhere.
pub struct Scores;

#[async_trait]
impl EventSink for Scores {
    fn name(&self) -> &'static str {
        "course_evaluation_scores"
    }

    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        if ev.topic != "forms.survey_answered" || ev.payload["subject_entity"] != "LmsEnrollment" {
            return Ok(());
        }
        let (Some(enrollment), Some(revision)) = (ev.payload["subject_id"].as_str().and_then(|v| v.parse::<Uuid>().ok()), ev.payload["revision"].as_i64())
        else {
            return Ok(());
        };
        let Some(score) = ev.payload["metric_score"].as_str().and_then(|v| Decimal::from_str(v).ok()) else { return Ok(()) };
        let ctx = Ctx::system(ev.tenant_id, k.registry.schema(ev.tenant_id).await?);
        let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
        let e = match k.get_tx(&ctx, &mut tx, "LmsEnrollment", enrollment, true).await {
            Ok(e) => e,
            Err(Error::NotFound(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        if e.get("lfrm_revision").and_then(Value::as_i64).is_some_and(|held| held >= revision) {
            return Ok(());
        }
        let Some(course_id) = id(&e, "course") else { return Ok(()) };
        let course = k.get_tx(&ctx, &mut tx, "LmsCourse", course_id, true).await?;
        let old = e.get("lfrm_score").filter(|v| !v.is_null()).map(|_| d(&e, "lfrm_score"));
        let total = d(&course, "lfrm_score_total") + score - old.unwrap_or_default();
        let answers = course.get("lfrm_answers").and_then(Value::as_i64).unwrap_or(0) + i64::from(old.is_none());
        let average = if answers > 0 { (total / Decimal::from(answers)).round_dp(2) } else { Decimal::ZERO };
        let mut c = Doc::new();
        c.insert("lfrm_score_total".into(), json!(total.to_string()));
        c.insert("lfrm_answers".into(), json!(answers));
        c.insert("lfrm_score".into(), json!(average.to_string()));
        k.set_values_tx(&ctx, &mut tx, "LmsCourse", course_id, c).await?;
        let mut v = Doc::new();
        v.insert("lfrm_score".into(), json!(score.to_string()));
        v.insert("lfrm_revision".into(), json!(revision));
        k.set_values_tx(&ctx, &mut tx, "LmsEnrollment", enrollment, v).await?;
        tx.commit().await?;
        Ok(())
    }
}
