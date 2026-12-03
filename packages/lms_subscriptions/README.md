# lms_subscriptions: Course Subscriptions

Package `lms_subscriptions` (depends on `lms` and `finance`; logic in `src/subscriptions.rs` of the `ferrum-app-lms` crate),
shipped as the connector app **Course Subscriptions** (`connectors/subscriptions/app.yaml`). Learn reads no Finance table.

## What it does

A course names the subscription access that includes it (**Included In**). A learner enrols in it without buying when:

- a customer of theirs (found by Finance from the address they signed in with) holds that access now, or
- an LMS Manager gave them a **Seat** of a customer who holds it now.

| Operation of Finance | Version | What Learn sends |
|---|---|---|
| `finance.subscription_access.holds` | `^0.3` | the access; a seat's customer, or nothing (the person asking's own customers) |

Finance is asked at each enrolment, never cached; an answer it cannot give is "not included". Seats: one learner once per
access and customer, never more than the seats the customer's subscriptions hold (refused with "every seat of this
subscription is taken (n of n)"). Enrolments already made stay when a subscription lapses; new ones stop. Learn Settings'
**Where to Subscribe** is shown to a learner who is not included. Erasing a learner's personal data clears their seats'
address.
