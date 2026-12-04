# lms_payments — Paid Courses

Package `lms_payments` (depends on `lms`, `commerce` and `payments`; logic in `src/payments.rs` of the `ferrum-app-lms` crate),
shipped as the connector app **Paid Courses** (`connectors/payments/app.yaml`). Commerce keeps the invoice, the item and the
promotions; Payments takes the money. Learn reads no table of either: it calls Payments' operations through the gate.

## Setup

| Where | Field | Meaning |
|---|---|---|
| Learn Settings | `lpay_company` | The company that invoices paid courses (its currency is the courses') |
| Learn Settings | `lpay_payment_account` | The payment account (Payments) learners pay courses through. Empty: courses cannot be bought |
| Learn Settings | `lpay_refund_days` | Default 14: withdrawing within this many days of paying, before completing the course, refunds it whole. 0: never |
| Course | `lpay_price` | Empty or 0: free. More: learners buy it before they are enrolled |
| Course | `lpay_item` | The item its invoices carry (required with a price): its income account and taxes apply |

## Payments' operations it uses

| Operation | Version | When | Key |
|---|---|---|---|
| `payments.payment_intent.create` | `^0.1` | Buy: what is owed on the invoice, `source_entity` `LmsCoursePurchase`, `purpose` `course` | `course:<lowest purchase of the invoice>:<n>` (n: how many payments it had; a new one only after the last ended) |
| `payments.payment_intent.refund` | `^0.1` | Withdrawing in time (`approve: false`); a payment taken after its purchase was cancelled (`approve: true`, else `false`) | `course-refund:<purchase>`, `course-late-refund:<purchase>` |
| `payments.payment_intent.void` | `^0.1` | A payment reopened by a capture taken back (its purchase's access ended) | `course-void:<purchase>`, then `course-void:<purchase>:<n>` for a later capture of it taken back again |
| `payments.payment_intent.read`, `.list` | `^0.1` | Every read of a payment (the page's way to pay, Buy pressed again, each event and the upkeep) and the count of a purchase's payments: never Payments' tables, never locked | none (queries) |
| `payments.payment_refund.read` | `^0.1` | A refund Learn asked, read back when Payments says it failed (and by the upkeep) | none (a query) |

## Buying

`POST /api/v1/LmsCourse/{id}/actions/buy` (any Learn role, on a published course open to self-enrolment whose prerequisites the
caller has completed) answers `{"purchase": {id, number, status, amount, paid_at, payment_url}}`:

1. It makes a **Course Purchase** (`LmsCoursePurchase`, `Awaiting Payment`) and a submitted sales invoice for the learner's
   customer, as ERP finds a person's (`portal::customer_for`). Two presses at once wait for each other and make one purchase.
2. It asks Payments for what is owed on the invoice; the purchase keeps the payment (`payment`), and the course page links to
   Payments' page (`payment_url`) while it may be paid.
3. When Payments takes the payment (it submits the payment entry against the invoice itself), Learn hears it, reads the payment and
   marks the purchase `Paid`, enrolling the learner (each course once), or reactivating the enrolment they had left.

Calling it again while the payment may be paid returns the same purchase; once it ended, the same invoice is asked for again. A
payment that ended unpaid cancels its purchases and their invoice while nothing of it is paid. The upkeep reads every payment a
purchase waits for. Upgrading from 0.3: purchases awaiting an old Commerce payment request are cancelled once.

## Rules

- A learner cannot enrol themselves in a paid course without a `Paid` purchase (or a subscription that includes it, with Course
  Subscriptions). This applies to new enrolments, Enrol Again and joining a learning path. Its instructors and LMS managers enrol anyone.
- Withdrawing within the refund period credits the invoice in full (a submitted credit note) and asks Payments for the payment back
  (`payment_refund`). The purchase becomes `Refund Requested`, and a person approves the refund in Payments. After the period, the
  purchase stays `Paid` and Enrol Again needs no new purchase.
- The money coming back by another way also ends the access, once: a credit note against the course's invoice, or a refund of all of
  the payment made in Payments (`payments.refund_succeeded`, then the payment read). The purchase becomes `Refund Requested` and the
  enrolment is withdrawn, progress kept. A capture Payments takes back (`intent_capture_reversed`) ends the access the same way, and
  the reopened payment is voided.
- A refund that fails in Payments (`payments.refund_failed`, then the refund read back) leaves the purchase `Refund Failed` with
  Payments' reason; an LMS manager's Ask Refund Again asks it once more, under `course-refund:<attempt>:<purchase>`.
- A course is never paid for twice: every Buy, of a course or a bundle, holds the buy lock of each course it gives; a course already
  bought or being paid for, alone or in a bundle, refuses the other Buy, naming the course.
- Learners read their own purchases. Instructors read all of them, and LMS managers read and export them.
