//! Learn and People: a completed course is recorded on the employee's HR training record through HR's own operation,
//! over the platform's gate, in the transaction of the completion (the `uses` of `packages/lms_hr/package.yaml`).
//! Learn reads and writes no HR table. Where the connector is not installed nothing happens.

use crate::util::{self, cut, doc_id, s};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, Doc, Error, Kernel, Result, Tx};
use serde_json::json;
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "lms_hr";
/// HR's operations Learn and People uses: each declared in its package with the versions it was built for.
pub(crate) const FIND_EMPLOYEE: &str = "hr.company.find_employee";
pub(crate) const RECORD_TRAINING: &str = "hr.employee.record_training";
/// Most characters of a training's name HR keeps.
const NAME: usize = 140;

/// Records the completed `enrollment` in HR when the connector is installed. A refusal by HR (no such employee, a
/// version out of range, a rule of its own) is logged and does not undo the completion; a database error that
/// is worth retrying is returned, so the whole completion is retried.
pub(crate) async fn record(k: &Kernel, ctx: &Ctx, tx: &mut Tx, enrollment: &Doc, course: &Doc, cert: Option<&Doc>) -> Result<()> {
    if !ctx.schema.packages.iter().any(|p| p == PACKAGE) {
        return Ok(());
    }
    let me = doc_id(enrollment)?;
    match record_in_hr(k, ctx, tx, enrollment, course, cert).await {
        Err(e) if !e.is_retryable() && is_refusal(&e) => {
            tracing::warn!(enrollment = %me, "HR did not record the completed course: {e}");
            Ok(())
        }
        other => other,
    }
}

/// What HR (or the gate) said no to, as opposed to a fault of Learn's own transaction.
fn is_refusal(e: &Error) -> bool {
    !matches!(e, Error::Internal(_) | Error::Db(_))
}

async fn record_in_hr(k: &Kernel, ctx: &Ctx, tx: &mut Tx, enrollment: &Doc, course: &Doc, cert: Option<&Doc>) -> Result<()> {
    let me = doc_id(enrollment)?;
    let learner = s(enrollment, "learner").unwrap_or_default().trim().to_lowercase();
    let handle = crate::keys::handle(k)?;
    // The employee who signs in as the learner: asked of each company, as HR keeps its people by company.
    let companies = k.find_tx(&util::sys(ctx), tx, "Company", &[], None, 50).await?;
    let mut employee: Option<Uuid> = None;
    for company in companies {
        let input = json!({"id": company.get("id"), "params": {"email": learner}});
        // A query answers as the caller, and a learner reads no employee: the lookup is asked as the engine (it answers an id
        // and nothing else), on the same transaction.
        let found = k.call_tx(&handle, &util::sys(ctx), tx, &Invocation::new(FIND_EMPLOYEE, input)).await?;
        if let Some(e) = found.result["employee"].as_str().and_then(|v| v.parse().ok()) {
            employee = Some(e);
            break;
        }
    }
    // Not an employee: nothing to record.
    let Some(employee) = employee else { return Ok(()) };
    let mut params =
        json!({"program_name": cut(s(course, "title").unwrap_or_default(), NAME), "source": format!("lms:{me}"), "completed_on": ctx.today().to_string()});
    if let Some(until) = cert.and_then(|c| c.get("expires_on")).filter(|v| !v.is_null()) {
        params["valid_until"] = until.clone();
    }
    let done = k.call_tx(&handle, ctx, tx, &Invocation::new(RECORD_TRAINING, json!({"id": employee, "params": params})).key(format!("training:{me}"))).await?;
    let created = done.result["created"].to_string();
    tracing::debug!(enrollment = %me, created = %created, "the completed course is on the employee's training record");
    Ok(())
}
