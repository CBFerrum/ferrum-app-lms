//! Course subscriptions and team seats (S3-10, the `lms_subscriptions` package, with Finance). A course may be included in
//! a subscription's access (`lsub_access`): a learner whose own customer holds that access, or who was given a seat of a
//! customer that holds it, enrols in the course without buying. Finance answers whether a customer holds an access, and
//! with how many seats, through its own operation (`finance.subscription_access.holds`, the `uses` of the package);
//! Learn reads no Finance table, and asks at each enrolment (never cached). An answer Finance cannot give means "not
//! included": the learner is asked to buy, never let in. Enrolments made stay when a subscription lapses: it stops new
//! ones.
//!
//! Seats are kept by LMS Managers: one learner per seat, never more seats of a customer's access than it holds, under an
//! advisory lock per (access, customer) held to the end of the transaction (seats are rows; no row lock covers "this
//! customer's seats").

use crate::util::{self, doc_id, id, s, sys};
use async_trait::async_trait;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Map, json};
use std::str::FromStr;
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "lms_subscriptions";
/// Finance's operation the package uses, declared with the version it was built for.
pub(crate) const HOLDS: &str = "finance.subscription_access.holds";
/// Most seats of one learner looked at for one enrolment.
const SEATS_ASKED: i64 = 20;

/// What Finance says of an access for a customer.
pub(crate) struct Held {
    pub holds: bool,
    pub seats: Decimal,
}

/// The one place Finance is asked: whether `customer` (none: the customers of the person `ctx` is, by the address they
/// signed in with) holds `access` now. A refusal or an absent Finance is "does not hold", logged; any other error is
/// returned.
pub(crate) async fn holds(k: &Kernel, ctx: &Ctx, tx: &mut Tx, access: Uuid, customer: Option<Uuid>) -> Result<Held> {
    let mut params = Map::new();
    if let Some(c) = customer {
        params.insert("customer".into(), json!(c.to_string()));
    }
    let inv = Invocation::new(HOLDS, json!({"id": access.to_string(), "params": params}));
    match k.call_tx(&crate::keys::handle(k)?, ctx, tx, &inv).await {
        Ok(r) => Ok(Held {
            holds: r.result["holds"].as_bool().unwrap_or(false),
            seats: r.result["seats"].as_str().and_then(|v| Decimal::from_str(v).ok()).unwrap_or_default(),
        }),
        Err(e @ (Error::Unavailable(_) | Error::Refused { .. } | Error::Forbidden(_) | Error::NotFound(_))) => {
            tracing::warn!(%access, "Finance did not say whether the access is held, so it is not: {e}");
            Ok(Held { holds: false, seats: Decimal::ZERO })
        }
        Err(e) => Err(e),
    }
}

/// Whether `learner` enrols in `course` without buying: the course is included in an access their own customer holds,
/// or a customer who holds it gave them a seat.
pub(crate) async fn included(k: &Kernel, ctx: &Ctx, tx: &mut Tx, course: &Doc, learner: &str) -> Result<bool> {
    if !ctx.schema.packages.iter().any(|p| p == PACKAGE) {
        return Ok(false);
    }
    let Some(access) = id(course, "lsub_access") else { return Ok(false) };
    let learner = learner.trim().to_lowercase();
    // Their own customers, asked as the learner: Finance finds them by the address the person signed in with.
    let own = if !ctx.is_system && ctx.email.eq_ignore_ascii_case(&learner) {
        Some(ctx.clone())
    } else {
        match util::user(tx, ctx.tenant, &learner).await? {
            Some(u) => Some(k.load_ctx(ctx.tenant, u.id, None, "lms-subscription".into()).await?),
            None => None,
        }
    };
    if let Some(person) = own
        && holds(k, &person, tx, access, None).await?.holds
    {
        return Ok(true);
    }
    let seats: Vec<Uuid> = sqlx::query_scalar(
        "select customer from e_lms_seat where tenant_id = $1 and access = $2 and lower(learner) = $3 and customer is not null order by id limit $4",
    )
    .bind(ctx.tenant)
    .bind(access)
    .bind(&learner)
    .bind(SEATS_ASKED)
    .fetch_all(&mut **tx)
    .await?;
    let sctx = sys(ctx);
    for customer in seats {
        if holds(k, &sctx, tx, access, Some(customer)).await?.holds {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Where a learner who is not included subscribes (Learn Settings' `lsub_subscribe_url`), if the workspace says.
pub(crate) async fn subscribe_url(k: &Kernel, ctx: &Ctx, tx: &mut Tx) -> Result<Option<String>> {
    if !ctx.schema.packages.iter().any(|p| p == PACKAGE) {
        return Ok(None);
    }
    let settings = k.find_tx(&sys(ctx), tx, "LmsSettings", &[], None, 1).await?;
    Ok(settings.first().and_then(|st| s(st, "lsub_subscribe_url")).map(str::to_string))
}

/// On seats: one learner, once per access and customer, within the seats the customer's subscription holds.
pub struct SeatHook;

#[async_trait]
impl DocHook for SeatHook {
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if let Some(l) = s(doc, "learner") {
            let lower = l.trim().to_lowercase();
            doc.insert("learner".into(), json!(lower));
        }
        // Who gave the seat: set when it is made, kept after.
        if s(doc, "assigned_by").is_none() {
            doc.insert("assigned_by".into(), json!(hc.ctx.email));
        }
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let (Some(access), Some(customer), Some(learner)) = (id(doc, "access"), id(doc, "customer"), s(doc, "learner")) else { return Ok(()) };
        let me = doc_id(doc).ok();
        // The check and the save are one step per (access, customer): two seats saved at once cannot both take the last.
        sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("lms-seat:{}:{access}:{customer}", hc.ctx.tenant))
            .execute(&mut **hc.tx)
            .await?;
        let twice: bool = sqlx::query_scalar(
            "select exists(select 1 from e_lms_seat where tenant_id = $1 and access = $2 and customer = $3 and lower(learner) = $4 and id is distinct from $5)",
        )
        .bind(hc.ctx.tenant)
        .bind(access)
        .bind(customer)
        .bind(learner.to_lowercase())
        .bind(me)
        .fetch_one(&mut **hc.tx)
        .await?;
        if twice {
            return Err(Error::field("learner", "has a seat of this subscription already"));
        }
        let held = holds(hc.kernel, &sys(hc.ctx), hc.tx, access, Some(customer)).await?;
        if !held.holds {
            return Err(Error::field("customer", "does not hold this subscription now"));
        }
        let taken: i64 =
            sqlx::query_scalar("select count(*) from e_lms_seat where tenant_id = $1 and access = $2 and customer = $3 and id is distinct from $4")
                .bind(hc.ctx.tenant)
                .bind(access)
                .bind(customer)
                .bind(me)
                .fetch_one(&mut **hc.tx)
                .await?;
        let quantity = held.seats.floor();
        if Decimal::from(taken + 1) > quantity {
            return Err(Error::field("learner", format!("every seat of this subscription is taken ({quantity} of {quantity})")));
        }
        Ok(())
    }
}
