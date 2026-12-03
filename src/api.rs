//! Learn's operations anyone may call (LMS-API-1, A11): a public course's outline, a free-preview lesson, and the check of a
//! certificate's code. Each is a declared, read-only action (`audience: anyone`), answered by [`ApiHook`] with what its
//! contract's `returns` lists and nothing else. The public pages (`site.rs`) decide what a visitor may see with the same
//! functions, so the two never disagree.

use crate::util::{b, doc_id, id, load, s, sys};
use async_trait::async_trait;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result, Tx};
use serde_json::{Value, json};
use uuid::Uuid;

/// Most characters of a certificate code looked up.
const CODE: usize = 64;

/// A course anyone may see: published and public.
pub(crate) fn public(course: &Doc) -> bool {
    s(course, "status") == Some("Published") && s(course, "visibility") == Some("Public")
}

/// The free-preview lesson `lesson` of a public course (of `course`, when given), read as the system; not found otherwise.
pub(crate) async fn preview_lesson(k: &Kernel, ctx: &Ctx, tx: &mut Tx, lesson: Uuid, course: Option<Uuid>) -> Result<Doc> {
    let missing = || Error::NotFound("lesson".into());
    let sctx = sys(ctx);
    let l = match load(k, &sctx, tx, "LmsLesson", lesson).await {
        Ok(l) => l,
        Err(Error::NotFound(_)) => return Err(missing()),
        Err(e) => return Err(e),
    };
    let of = id(&l, "course").ok_or_else(missing)?;
    if !b(&l, "is_preview") || course.is_some_and(|c| c != of) {
        return Err(missing());
    }
    match load(k, &sctx, tx, "LmsCourse", of).await {
        Ok(c) if public(&c) => Ok(l),
        Ok(_) | Err(Error::NotFound(_)) => Err(missing()),
        Err(e) => Err(e),
    }
}

/// `lms.lms_course.outline`: the chapters and lesson titles of a public course, with which lessons are free to preview.
pub(crate) async fn outline(k: &Kernel, ctx: &Ctx, tx: &mut Tx, course: &Doc) -> Result<Value> {
    if !public(course) {
        return Err(Error::NotFound("course".into()));
    }
    let full = crate::enrollment::outline(k, &sys(ctx), tx, course, None).await?;
    let chapters: Vec<Value> = full["chapters"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|ch| {
            let lessons: Vec<Value> = ch["lessons"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|l| {
                    json!({"id": l["id"], "title": l["title"], "lesson_type": l["lesson_type"], "duration_minutes": l["duration_minutes"],
                           "preview": l["is_preview"].as_bool().unwrap_or(false)})
                })
                .collect();
            json!({"title": ch["title"], "lessons": lessons})
        })
        .collect();
    Ok(json!({"chapters": chapters}))
}

/// `lms.lms_lesson.preview`: what a free-preview lesson of a public course shows.
pub(crate) async fn preview(k: &Kernel, ctx: &Ctx, tx: &mut Tx, lesson: Uuid) -> Result<Value> {
    let l = preview_lesson(k, ctx, tx, lesson, None).await?;
    Ok(json!({"title": l.get("title"), "lesson_type": l.get("lesson_type"), "body": l.get("content"), "video": l.get("video_embed_url")}))
}

/// `lms.lms_certificate.verify`: whether a certificate with this code exists, and then only its holder's name, the course,
/// the day and whether it still stands. Any wrong code gets the same answer.
pub(crate) async fn verify(k: &Kernel, ctx: &Ctx, tx: &mut Tx, code: &str) -> Result<Value> {
    let none = json!({"valid": false, "holder": null, "course": null, "issued_on": null, "status": null});
    let code = code.trim();
    if code.is_empty() || code.chars().count() > CODE {
        return Ok(none);
    }
    let Some(cert) = crate::certificate::by_code(tx, ctx.tenant, code).await? else { return Ok(none) };
    let doc = load(k, &sys(ctx), tx, "LmsCertificate", cert).await?;
    let seen = crate::certificate::public_view(&doc, ctx.today());
    Ok(
        json!({"valid": seen["valid"], "holder": seen["learner_name"], "course": seen["course_title"], "issued_on": seen["issued_on"], "status": seen["status"]}),
    )
}

/// The three operations, on courses, lessons and certificates.
pub struct ApiHook;

#[async_trait]
impl DocHook for ApiHook {
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        match name {
            // Registered on courses, lessons and certificates: each name arrives from its own entity only.
            "outline" => {
                let course = load(hc.kernel, &sys(hc.ctx), hc.tx, "LmsCourse", doc_id(doc)?).await?;
                Ok(Some(outline(hc.kernel, hc.ctx, hc.tx, &course).await?))
            }
            "preview" => Ok(Some(preview(hc.kernel, hc.ctx, hc.tx, doc_id(doc)?).await?)),
            _ => Ok(None),
        }
    }

    async fn collection(&self, hc: &mut HookCtx<'_>, name: &str, params: &Value) -> Result<Option<Value>> {
        if name != "verify" {
            return Ok(None);
        }
        let code = params.get("code").and_then(Value::as_str).unwrap_or_default();
        Ok(Some(verify(hc.kernel, hc.ctx, hc.tx, code).await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_published_public_courses_are_public() {
        let c = |status: &str, visibility: &str| serde_json::from_value::<Doc>(json!({"status": status, "visibility": visibility})).unwrap();
        assert!(public(&c("Published", "Public")));
        assert!(!public(&c("Draft", "Public")) && !public(&c("Published", "Internal")) && !public(&c("Archived", "Public")));
    }
}
