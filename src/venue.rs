//! Venues: the rooms live sessions are held in. A venue is not booked for two overlapping sessions, and a cohort that
//! meets in a venue with seats is not larger than the smallest one. The check and the save are one step: an advisory
//! lock per venue is held to the end of the transaction, since sessions are rows of different cohorts and no row lock
//! covers "this venue".

use crate::util::{id, int, rows, time};
use chrono::{DateTime, Duration, Utc};
use ferrum_kernel::{Doc, FieldError, HookCtx, Result};
use std::collections::BTreeSet;
use uuid::Uuid;

/// Row errors (and a `capacity` error) of the cohort's sessions held in venues.
pub async fn check(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<Vec<FieldError>> {
    let sessions = rows(doc, "sessions");
    let held: Vec<(usize, Uuid, DateTime<Utc>, DateTime<Utc>)> = sessions
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let (venue, start) = (id(r, "venue")?, time(r, "starts_at")?);
            Some((i, venue, start, start + Duration::minutes(int(r, "duration_minutes").max(5))))
        })
        .collect();
    let mut errors = Vec::new();
    if held.is_empty() {
        return Ok(errors);
    }
    let venues: BTreeSet<Uuid> = held.iter().map(|h| h.1).collect();
    // One order for every cohort that saves: no two saves wait on each other.
    for v in &venues {
        sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))").bind(format!("lms:venue:{}:{v}", hc.ctx.tenant)).execute(&mut **hc.tx).await?;
    }
    let list: Vec<Uuid> = venues.iter().copied().collect();
    let known: Vec<(Uuid, bool, i64)> =
        sqlx::query_as("select id, coalesce(active, true), coalesce(seats, 0) from e_lms_venue where tenant_id = $1 and id = any($2)")
            .bind(hc.ctx.tenant)
            .bind(&list)
            .fetch_all(&mut **hc.tx)
            .await?;
    let now = Utc::now();
    let me = id(doc, "id");
    for (i, venue, start, end) in &held {
        match known.iter().find(|k| k.0 == *venue) {
            None => errors.push(FieldError::new("venue", "does not exist").in_row("sessions", *i)),
            // A room closed since only matters for what is still to come.
            Some((_, false, _)) if *start > now => errors.push(FieldError::new("venue", "is not in use any more").in_row("sessions", *i)),
            Some(_) => {
                if held.iter().any(|o| o.0 < *i && o.1 == *venue && o.2 < *end && *start < o.3) {
                    errors.push(FieldError::new("venue", "is held by another session of this cohort at the same time").in_row("sessions", *i));
                    continue;
                }
                let clash: Option<(String, DateTime<Utc>)> = sqlx::query_as(
                    "select c.title, s.starts_at from e_lms_cohort__sessions s join e_lms_cohort c on c.tenant_id = s.tenant_id and c.id = s.parent_id \
                     where s.tenant_id = $1 and s.venue = $2 and s.parent_id is distinct from $3 and s.starts_at < $5 \
                     and s.starts_at + make_interval(mins => coalesce(s.duration_minutes, 60)::int) > $4 order by s.starts_at limit 1",
                )
                .bind(hc.ctx.tenant)
                .bind(venue)
                .bind(me)
                .bind(start)
                .bind(end)
                .fetch_optional(&mut **hc.tx)
                .await?;
                if let Some((cohort, at)) = clash {
                    errors.push(FieldError::new("venue", format!("is held by {cohort} at {}", at.format("%Y-%m-%d %H:%M UTC"))).in_row("sessions", *i));
                }
            }
        }
    }
    if let Some(seats) = known.iter().map(|k| k.2).filter(|n| *n > 0).min() {
        let capacity = int(doc, "capacity");
        if capacity < 1 || capacity > seats {
            errors.push(FieldError::new("capacity", format!("the room has {seats} seats: give the cohort between 1 and {seats} places")));
        }
    }
    Ok(errors)
}
