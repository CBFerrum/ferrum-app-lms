//! Learn: courses, lessons, quizzes, enrolments, progress, certificates and a public course catalog.
//!
//! * Catalog (`catalog`, `video`): courses with chapters and ordered lessons (articles, videos on
//!   allowlisted hosts, documents, quizzes, assignments), learning paths, categories. Only a
//!   course's instructors and LMS managers change its content.
//! * Cohorts (`cohort`): dates, capacity, live sessions laid out in the cohort's time zone, and
//!   reminders sent once per session.
//! * Assessment (`quiz`, `grading`, `assignment`): question banks whose answer keys learners can
//!   never read, attempts with server-side timing, attempt limits that hold under concurrency and
//!   exact scores; assignments graded by instructors with resubmission rules.
//! * Learning (`enrollment`, `certificate`): enrolment rules (published, prerequisites, cohort
//!   capacity), server-computed progress, completion and certificates issued exactly once with a
//!   public verification code.
//! * Endpoints (`site`), notifications (`notice`, through Mail when installed) and reports.
//!
//! Hooks are registered per entity, so a tenant without the `lms` package never runs them.

mod announce;
mod api;
mod assignment;
mod catalog;
mod certificate;
mod cohort;
mod discussion;
mod enrollment;
mod evaluation;
mod gradebook;
mod grading;
mod group;
mod hr;
mod keys;
mod live;
mod lti;
mod media;
mod notice;
mod path;
mod payments;
mod peer;
mod quiz;
mod reports;
mod rules;
pub mod scorm;
mod signup;
mod site;
mod subscriptions;
mod util;
mod venue;
mod video;
mod waitlist;
pub mod xapi;

use ferrum_domain::reports::ReportSource;
use ferrum_kernel::{Ctx, Error, HookRegistry, Kernel, Result};
use std::sync::Arc;
use uuid::Uuid;

include!(concat!(env!("OUT_DIR"), "/packages.rs"));
include!(concat!(env!("OUT_DIR"), "/ui.rs"));

/// This app's manifest (`app.yaml`).
pub const MANIFEST: &str = include_str!("../app.yaml");

/// This app's metadata packages, embedded at build time.
pub fn packages() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    ferrum_meta::catalog::load_embedded(EMBEDDED)
}

/// Registers this app's document hooks (and web endpoints).
/// Call it inside the platform's registration of the app, `hooks.app("lms", …)`: it takes its own vault handle
/// there, which reads its secret fields (`keys.rs`).
pub fn register(hooks: &mut HookRegistry) {
    let site: Arc<dyn ferrum_kernel::Site> = Arc::new(site::LearnSite);
    keys::remember(&site, hooks.vault());
    hooks
        .register("LmsSettings", Arc::new(catalog::SettingsHook))
        .register("LmsCourse", Arc::new(catalog::CourseHook))
        .register("LmsChapter", Arc::new(catalog::ChapterHook))
        .register("LmsLesson", Arc::new(catalog::LessonHook))
        .register("LmsLearningPath", Arc::new(catalog::PathHook))
        .register("LmsPathProgress", Arc::new(path::ProgressHook))
        .register("LmsCourse", Arc::new(waitlist::WaitlistHook))
        .register("LmsWaitlistEntry", Arc::new(waitlist::EntryHook))
        .register("LmsCohort", Arc::new(cohort::CohortHook))
        .register("LmsEnrollmentRule", Arc::new(rules::RuleHook))
        .register("LmsProgramme", Arc::new(rules::ProgrammeHook))
        .register("LmsQuiz", Arc::new(quiz::QuizHook))
        .register("LmsQuestion", Arc::new(quiz::QuestionHook))
        .register("LmsQuizAttempt", Arc::new(quiz::AttemptHook))
        .register("LmsAssignment", Arc::new(assignment::AssignmentHook))
        .register("LmsRubric", Arc::new(assignment::RubricHook))
        .register("LmsGradeItem", Arc::new(gradebook::ItemHook))
        .register("LmsGradeEntry", Arc::new(gradebook::EntryHook))
        .register("LmsCourse", Arc::new(discussion::CourseHook))
        .register("LmsPost", Arc::new(discussion::PostHook))
        .register("LmsCourse", Arc::new(announce::AnnounceHook))
        .register("LmsAnnouncement", Arc::new(announce::NoticeHook))
        .register("LmsAssignmentSubmission", Arc::new(assignment::SubmissionHook))
        .register("LmsPeerReview", Arc::new(peer::PeerReviewHook))
        .register("LmsAssignmentGroup", Arc::new(group::GroupHook))
        .register("LmsEnrollment", Arc::new(enrollment::EnrollmentHook))
        .register("LmsLessonProgress", Arc::new(enrollment::ProgressHook))
        .register("LmsPackageProgress", Arc::new(scorm::ProgressHook))
        .register("LmsLtiTool", Arc::new(lti::ToolHook))
        .register("LmsCertificate", Arc::new(certificate::CertificateHook))
        // What anyone may call: a public course's outline, a free-preview lesson, a certificate's check.
        .register("LmsCourse", Arc::new(api::ApiHook))
        .register("LmsLesson", Arc::new(api::ApiHook))
        .register("LmsCertificate", Arc::new(api::ApiHook))
        .add_site(util::PACKAGE, site)
        // People who signed themselves up on a course page are enrolled in it (or it is bought for them).
        .add_event_sink(Arc::new(signup::SignupSink));
    // The connector with Forms: an answered course evaluation is kept, only where Course Evaluations is installed.
    hooks.scoped(&[evaluation::PACKAGE.to_string()], |h| {
        h.add_event_sink(Arc::new(evaluation::Scores));
    });
    // The connector with Finance's subscriptions: seats, only where Course Subscriptions is installed.
    hooks.scoped(&[subscriptions::PACKAGE.to_string()], |h| {
        h.register("LmsSeat", Arc::new(subscriptions::SeatHook));
    });
    // The connector with Commerce and Payments: only where Paid Courses is installed. Payments' events about course
    // payments are followed by reading the payment (payments.rs).
    hooks.scoped(&[payments::PACKAGE.to_string()], |h| {
        h.register("LmsCourse", Arc::new(payments::CourseHook))
            .register("LmsEnrollment", Arc::new(payments::EnrollmentHook))
            .register("SalesInvoice", Arc::new(payments::ReturnHook))
            .register("LmsCourseBundle", Arc::new(payments::BundleHook))
            .register("LmsCoursePurchase", Arc::new(payments::PurchaseHook))
            .add_event_sink(Arc::new(payments::CoursePayments));
    });
}

/// The manifest of the connector app with Commerce and Payments (`connectors/payments/app.yaml`): its package is
/// `lms_payments`, its code this crate's. It ships with Learn.
pub const CONNECTOR_MANIFEST: &str = include_str!("../connectors/payments/app.yaml");

/// The manifest of the connector app with HR (`connectors/hr/app.yaml`): its package is `lms_hr`, its code this crate's.
/// It ships with Learn.
pub const HR_CONNECTOR_MANIFEST: &str = include_str!("../connectors/hr/app.yaml");

/// The manifest of the connector app with Forms (`connectors/forms/app.yaml`): its package is `lms_forms`, its code this
/// crate's (`evaluation.rs`). It ships with Learn.
pub const FORMS_CONNECTOR_MANIFEST: &str = include_str!("../connectors/forms/app.yaml");

/// The manifest of the connector app with Finance's subscriptions (`connectors/subscriptions/app.yaml`): its package is
/// `lms_subscriptions`, its code this crate's (`subscriptions.rs`). It ships with Learn.
pub const SUBSCRIPTIONS_MANIFEST: &str = include_str!("../connectors/subscriptions/app.yaml");

/// This app's reports.
pub fn reports() -> Vec<Arc<dyn ReportSource>> {
    vec![Arc::new(reports::LearnReports)]
}

/// Upkeep for one workspace with Learn, called by the platform as it comes due; must be idempotent and cheap:
/// closes quiz attempts whose time ran out, sends live-session reminders, completes enrolments that course changes
/// finished, reminds learners of due and overdue enrolments, and purges old reminder bookkeeping. A failing
/// step is logged and does not stop the others; the first error is returned.
pub async fn maintenance(k: &Kernel, tenant: Uuid) -> Result<()> {
    maintenance_at(k, tenant, util::now()).await
}

/// [`maintenance`] as of `at`: what is due, overdue or expiring is read against that instant, so a
/// test can step the clock. Steps that watch the database's own clock (attempt deadlines, sessions)
/// are unaffected.
pub async fn maintenance_at(k: &Kernel, tenant: Uuid, at: chrono::DateTime<chrono::Utc>) -> Result<()> {
    let ctx = Ctx::system(tenant, k.registry.schema(tenant).await?);
    let mut first_error: Option<Error> = None;
    let steps = [
        ("attempt deadlines", quiz::expire_attempts(k, &ctx).await),
        ("session reminders", cohort::send_reminders(k, &ctx).await),
        ("live attendance", live::close_ended(k, &ctx).await),
        ("completions", enrollment::complete_ready(k, &ctx).await),
        ("learning paths", path::advance_paths(k, &ctx).await),
        ("due reminders", enrollment::send_due_reminders(k, &ctx, at).await),
        ("expired certificates", certificate::expire_all(k, &ctx, at).await),
        ("recertification", enrollment::recertify(k, &ctx, at).await),
        ("enrolment rules", rules::apply(k, &ctx, at).await),
        ("waitlists", waitlist::promote_all(k, &ctx).await),
        ("course payments", payments::upkeep(k, &ctx).await),
        ("purge", purge(k, tenant).await),
        ("lti tokens", lti::purge(k, tenant).await),
    ];
    for (step, outcome) in steps {
        match outcome {
            Ok(n) if n > 0 => tracing::info!(%tenant, step, n, "learn maintenance"),
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(%tenant, step, "learn maintenance failed: {e}");
                first_error.get_or_insert(e);
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Reminder bookkeeping of sessions long past.
async fn purge(k: &Kernel, tenant: Uuid) -> Result<usize> {
    let mut tx = k.db.tenant_tx(tenant).await?;
    let n = sqlx::query("delete from lms_session_reminder where tenant_id = $1 and starts_at < now() - interval '90 days'")
        .bind(tenant)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(n as usize)
}

#[cfg(test)]
mod tests {
    #[test]
    fn packages_are_valid() {
        let mut all = ferrum_domain::packages().expect("platform packages");
        all.extend(ferrum_app_erp::packages().expect("ERP's packages"));
        // Paid Courses invoice through Commerce and take the money through Payments (Commerce's Finance connector is left out).
        all.extend(
            ferrum_app_commerce::packages()
                .expect("Commerce's packages")
                .into_iter()
                .filter(|p| !["commerce_subscriptions", "commerce_telecom"].contains(&p.name())),
        );
        all.extend(ferrum_app_payments::packages().expect("Payments' packages"));
        all.extend(
            super::packages()
                .expect("app packages")
                .into_iter()
                .filter(|p| ![super::hr::PACKAGE, super::evaluation::PACKAGE, "lms_subscriptions"].contains(&p.name())),
        );
        let catalog = ferrum_meta::Catalog::from_packages(all).unwrap_or_else(|e| panic!("{e}"));
        let selling = ferrum_meta::effective::build(&catalog, &["lms".into(), "commerce".into(), "payments".into(), super::payments::PACKAGE.into()], &[], 1)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(selling.warnings.is_empty(), "{:?}", selling.warnings);
        assert!(selling.entity("LmsCourse").is_some_and(|c| c.field("lpay_price").is_some() && c.def.actions.iter().any(|a| a.name == "buy")));
        assert!(selling.entity("LmsCoursePurchase").is_some(), "the connector's purchases");
        // What it calls of Payments is what its package declares, at the versions it was built for.
        let uses: Vec<(&str, &str)> =
            catalog.package(super::payments::PACKAGE).unwrap().manifest.uses.iter().map(|u| (u.capability.as_str(), u.version.as_str())).collect();
        assert_eq!(
            uses,
            [
                (super::payments::CREATE, "^0.1"),
                (super::payments::VOID, "^0.1"),
                (super::payments::REFUND, "^0.1"),
                (super::payments::READ, "^0.1"),
                (super::payments::LIST, "^0.1"),
                (super::payments::REFUND_READ, "^0.1")
            ]
        );
        assert!(selling.entity("LmsCoursePurchase").is_some_and(|p| p.field("payment").is_some() && p.field("payment_request").is_none()));
        assert!(super::CONNECTOR_MANIFEST.contains("packages: [lms_payments]"));
        // The connector with HR calls HR's operations through the gate, at the versions it was built for.
        let mut people = ferrum_domain::packages().expect("platform packages");
        people.extend(ferrum_app_erp::packages().expect("ERP's packages"));
        people.extend(ferrum_app_hr::packages().expect("HR's packages"));
        people.extend(
            super::packages()
                .expect("app packages")
                .into_iter()
                .filter(|p| ![super::payments::PACKAGE, super::evaluation::PACKAGE, "lms_subscriptions"].contains(&p.name())),
        );
        let linked = ferrum_meta::Catalog::from_packages(people).unwrap_or_else(|e| panic!("{e}"));
        let uses: Vec<(&str, &str)> =
            linked.package(super::hr::PACKAGE).unwrap().manifest.uses.iter().map(|u| (u.capability.as_str(), u.version.as_str())).collect();
        assert_eq!(uses, [(super::hr::FIND_EMPLOYEE, "^0.14"), (super::hr::RECORD_TRAINING, "^0.14")]);
        assert!(super::HR_CONNECTOR_MANIFEST.contains("packages: [lms_hr]"));
        // The connector with Forms calls Forms' operation through the gate, at the version it was built for.
        let mut surveys = ferrum_domain::packages().expect("platform packages");
        surveys.extend(ferrum_app_forms::packages().expect("Forms' packages"));
        surveys.extend(super::packages().expect("app packages").into_iter().filter(|p| ["lms", super::evaluation::PACKAGE].contains(&p.name())));
        let asked = ferrum_meta::Catalog::from_packages(surveys).unwrap_or_else(|e| panic!("{e}"));
        let uses: Vec<(&str, &str)> =
            asked.package(super::evaluation::PACKAGE).unwrap().manifest.uses.iter().map(|u| (u.capability.as_str(), u.version.as_str())).collect();
        assert_eq!(uses, [(super::evaluation::SEND_SURVEY, "^0.2")]);
        let evaluated =
            ferrum_meta::effective::build(&asked, &["lms".into(), "forms".into(), super::evaluation::PACKAGE.into()], &[], 1).unwrap_or_else(|e| panic!("{e}"));
        assert!(evaluated.warnings.is_empty(), "{:?}", evaluated.warnings);
        assert!(evaluated.entity("LmsCourse").is_some_and(|c| c.field("lfrm_score").is_some() && c.field("lfrm_answers").is_some()));
        assert!(super::FORMS_CONNECTOR_MANIFEST.contains("packages: [lms_forms]"));
        // The connector with Finance asks Finance's access check through the gate (Finance 0.3 is not on ERP's main: its
        // catalog is checked at the pin), at the version it was built for.
        let subs =
            super::packages().expect("app packages").into_iter().find(|p| p.name() == super::subscriptions::PACKAGE).expect("Course Subscriptions ships");
        let uses: Vec<(&str, &str)> = subs.manifest.uses.iter().map(|u| (u.capability.as_str(), u.version.as_str())).collect();
        assert_eq!(uses, [(super::subscriptions::HOLDS, "^0.3")]);
        assert!(super::SUBSCRIPTIONS_MANIFEST.contains("packages: [lms_subscriptions]"));
        let schema = ferrum_meta::effective::build(&catalog, &["lms".to_string()], &[], 1).unwrap_or_else(|e| panic!("{e}"));
        assert!(schema.warnings.is_empty(), "{:?}", schema.warnings);
        assert!(schema.entity("LmsCertificate").is_some_and(|e| e.print_template.is_some()), "the certificate print template ships");
        for role in ["LMS Manager", "Instructor", "Learner"] {
            assert!(schema.roles.iter().any(|r| r.name == role), "{role}");
        }
        let learner = schema.roles.iter().find(|r| r.name == "Learner").unwrap();
        for secret in ["LmsQuestion", "LmsQuiz", "LmsLesson", "LmsChapter", "LmsAssignment", "LmsCohort"] {
            assert!(!learner.permissions.iter().any(|p| p.entity == secret || p.entity == "*"), "learners must not read {secret}");
        }
        assert!(super::MANIFEST.contains("packages: [lms]"));
    }

    #[test]
    fn the_interface_is_a_release_the_platform_takes() {
        let m = ferrum_apps::AppManifest::parse(super::MANIFEST).expect("app.yaml");
        assert_eq!(m.routes(), vec![("lms".to_string(), vec![])]);
        assert_eq!(m.public_paths(), vec!["lms/c"], "the public catalog, course pages and certificate check");
        let files = super::UI.iter().map(|(p, b)| (p.to_string(), b.to_vec())).collect();
        let ui = ferrum_apps::ui::prepare("lms", files).expect("ui/dist is an interface release");
        assert!(super::UI.iter().any(|(p, _)| *p == "index.html") && !super::UI.iter().any(|(p, _)| p.starts_with('.')), "{}", ui.digest);
    }
}
