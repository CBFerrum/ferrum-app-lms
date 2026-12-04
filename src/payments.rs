//! Paid courses (the `lms_payments` package, with Commerce for the invoice, the item and the promotions, and Payments for
//! the money). A course with a price is bought on its page: its Buy action invoices the learner and asks Payments for
//! what is owed on the invoice as a payment of the payment account Learn Settings name; the payment taken enrols them.
//! Nobody enrols themselves in a paid course they have not paid for; instructors and LMS managers still enrol anyone.
//! Withdrawing within the refund period, before completing the course, credits the invoice and asks Payments for the
//! payment back (a person in Payments approves it). A purchase whose payment ended unpaid is cancelled with its invoice.
//!
//! Payments' operations are called through the platform's gate in the learner's transaction as Learn (the `uses` of
//! `packages/lms_payments/package.yaml`), each once per key. Payments' events are hints: each is claimed once, then the
//! payment is read and the purchase moved by what it says now; the upkeep reads the payments purchases wait for, so a
//! lost event changes nothing. On capture Payments itself submits the payment entry against the invoice, once.

use crate::enrollment::{self, ACTIVE, Outcome, WITHDRAWN};
use crate::notice::{self, Notice};
use crate::util::{self, b, d, doc_id, elevated, id, load, s, sys};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use ferrum_domain::util::{get, money, rows, set};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::outbox::{self, Event};
use ferrum_kernel::{Ctx, Doc, DocHook, Error, EventSink, HookCtx, Kernel, Result, Tx};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const PACKAGE: &str = "lms_payments";

/// Payments' operations Paid Courses uses: each declared in its package with the versions it was built for.
pub(crate) const CREATE: &str = "payments.payment_intent.create";
/// A payment reopened by a capture taken back is voided, so the money gone is not taken a second time for an ended purchase.
pub(crate) const VOID: &str = "payments.payment_intent.void";
pub(crate) const REFUND: &str = "payments.payment_intent.refund";
/// Payments' payments are read through its operations, never its tables, and never locked: the purchase's row lock and
/// the `lms-buy` lock serialise everything Learn does with them.
pub(crate) const READ: &str = "payments.payment_intent.read";
pub(crate) const LIST: &str = "payments.payment_intent.list";
/// A refund Learn asked, read back when Payments says it failed.
pub(crate) const REFUND_READ: &str = "payments.payment_refund.read";

/// Who claims Payments' events here (`outbox::first_time`).
const CONSUMER: &str = "lms.course_payments";
/// A payment still open to the payer, or being taken.
const LIVE: [&str; 4] = ["Open", "Awaiting Payer", "Processing", "Authorized"];
/// A payment that took nothing and never will.
const ENDED: [&str; 3] = ["Voided", "Expired", "Failed"];
/// What the purchases of a course ask Payments for (`purpose` of the payment).
const PURPOSE: &str = "course";

/// Payments' operation `capability` on `input`, as Learn, for `ctx`'s person, in `tx`, once per `key`: its result.
async fn call(k: &Kernel, ctx: &Ctx, tx: &mut Tx, capability: &str, input: Value, key: String) -> Result<Value> {
    Ok(k.call_tx(&crate::keys::handle(k)?, ctx, tx, &Invocation::new(capability, input).key(key)).await?.result)
}

/// Payment `pi` as Payments reads it now (as the system, through the gate as Learn).
async fn read(k: &Kernel, ctx: &Ctx, tx: &mut Tx, pi: Uuid) -> Result<Doc> {
    let answer = k.call_tx(&crate::keys::handle(k)?, &sys(ctx), tx, &Invocation::new(READ, json!({"id": pi}))).await?.result;
    answer.as_object().cloned().ok_or_else(|| Error::internal("Payments answered no payment"))
}

/// How many payments Payments has made for purchase `source` (through the gate as Learn).
async fn payments_of(k: &Kernel, ctx: &Ctx, tx: &mut Tx, source: Uuid) -> Result<usize> {
    let input = json!({"filters": [["source_entity", "=", "LmsCoursePurchase"], ["source_id", "=", source.to_string()]], "limit": 1000});
    let answer = k.call_tx(&crate::keys::handle(k)?, &sys(ctx), tx, &Invocation::new(LIST, input)).await?.result;
    Ok(answer.get("rows").or_else(|| answer.get("items")).unwrap_or(&answer).as_array().map_or(0, Vec::len))
}

/// The id a result names under `field`.
fn made(result: &Value, field: &str) -> Result<Uuid> {
    result[field].as_str().and_then(|v| v.parse().ok()).ok_or_else(|| Error::internal(format!("Payments answered without its {field}")))
}

/// A refund of `amount` of the purchase's payment `pi` against `credit_note`, asked once per purchase (key
/// `course-refund:{purchase}`, or `course-late-refund:{purchase}` for a payment taken after the purchase was cancelled).
/// With `approve`, Learn approves it where an administrator granted it that; refused that, a person in Payments does.
async fn refund(
    k: &Kernel,
    ctx: &Ctx,
    tx: &mut Tx,
    step: &str,
    purchase: Uuid,
    pi: Uuid,
    amount: Decimal,
    credit_note: Option<Uuid>,
    note: &str,
    approve: bool,
) -> Result<Uuid> {
    let params = |approve: bool| json!({"id": pi, "params": {"amount": money(amount), "credit_note": credit_note, "reason": "Requested by Customer", "note": util::cut(note, 500), "approve": approve}});
    let key = format!("{step}:{purchase}");
    let asked = match approve {
        true => match call(k, ctx, tx, REFUND, params(true), key.clone()).await {
            Err(Error::Forbidden(_)) => call(k, ctx, tx, REFUND, params(false), key).await?,
            other => other?,
        },
        false => call(k, ctx, tx, REFUND, params(false), key).await?,
    };
    made(&asked, "refund")
}

const AWAITING: &str = "Awaiting Payment";
const PAID: &str = "Paid";
const CANCELLED: &str = "Cancelled";
const REFUNDING: &str = "Refund Requested";
const REFUND_FAILED: &str = "Refund Failed";
/// The channel courses are sold on, as ERP's promotions name it: a promotion for "Learn" applies to
/// course invoices only.
pub(crate) const CHANNEL: &str = "Learn";

/// Whether the workspace sells courses.
pub(crate) fn installed(ctx: &Ctx) -> bool {
    ctx.schema.packages.iter().any(|p| p == PACKAGE)
}

#[derive(Default)]
struct Terms {
    company: Option<Uuid>,
    /// The payment account (Payments) courses are paid through.
    account: Option<Uuid>,
    refund_days: i64,
}

async fn terms(tx: &mut Tx, tenant: Uuid) -> Result<Terms> {
    let row: Option<(Option<Uuid>, Option<Uuid>, Option<i64>)> =
        sqlx::query_as("select lpay_company, lpay_payment_account, lpay_refund_days from e_lms_settings where tenant_id = $1 limit 1")
            .bind(tenant)
            .fetch_optional(&mut **tx)
            .await?;
    let (company, account, days) = row.unwrap_or_default();
    Ok(Terms { company, account, refund_days: days.unwrap_or(14).max(0) })
}

/// Refused while no payment account is named.
fn no_account() -> Error {
    Error::invalid("courses cannot be bought yet: set the course payment account in Learn Settings")
}

/// The code of the currency courses are sold in: the selling company's.
async fn currency(tx: &mut Tx, tenant: Uuid) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "select cur.code from e_lms_settings st join e_company co on co.tenant_id = st.tenant_id and co.id = st.lpay_company \
         join e_currency cur on cur.tenant_id = co.tenant_id and cur.id = co.default_currency where st.tenant_id = $1 limit 1",
    )
    .bind(tenant)
    .fetch_optional(&mut **tx)
    .await?)
}

/// A course's price where courses are sold (more than nothing), and its currency's code.
pub(crate) async fn price(ctx: &Ctx, tx: &mut Tx, course: &Doc) -> Result<Option<(Decimal, Option<String>)>> {
    if !installed(ctx) || d(course, "lpay_price") <= Decimal::ZERO {
        return Ok(None);
    }
    Ok(Some((d(course, "lpay_price"), currency(tx, ctx.tenant).await?)))
}

/// A price as pages show it.
pub(crate) fn tag(amount: Decimal, currency: Option<String>) -> Value {
    json!({"amount": money(amount), "currency": currency})
}

/// Prices of these courses, for catalog cards (none where courses are not sold, or are free).
pub(crate) async fn prices(ctx: &Ctx, tx: &mut Tx, courses: &[Uuid]) -> Result<Vec<(Uuid, Value)>> {
    if !installed(ctx) || courses.is_empty() {
        return Ok(vec![]);
    }
    let rows: Vec<(Uuid, Decimal)> = sqlx::query_as("select id, lpay_price from e_lms_course where tenant_id = $1 and id = any($2) and lpay_price > 0")
        .bind(ctx.tenant)
        .bind(courses)
        .fetch_all(&mut **tx)
        .await?;
    if rows.is_empty() {
        return Ok(vec![]);
    }
    let code = currency(tx, ctx.tenant).await?;
    Ok(rows.into_iter().map(|(id, p)| (id, tag(p, code.clone()))).collect())
}

/// The learner's latest purchase of the course that is not cancelled: (id, status).
async fn latest(tx: &mut Tx, tenant: Uuid, course: Uuid, learner: &str) -> Result<Option<(Uuid, String)>> {
    Ok(sqlx::query_as(
        "select id, status from e_lms_course_purchase where tenant_id = $1 and course = $2 and lower(learner) = lower($3) and status <> 'Cancelled' \
         order by created_at desc, id desc limit 1",
    )
    .bind(tenant)
    .bind(course)
    .bind(learner)
    .fetch_optional(&mut **tx)
    .await?)
}

/// Refuses someone's own enrolment in a paid course they have not paid for, unless a subscription includes it for them
/// (Course Subscriptions, `subscriptions.rs`).
pub(crate) async fn check_paid(k: &Kernel, ctx: &Ctx, tx: &mut Tx, course: &Doc, learner: &str) -> Result<()> {
    if price(ctx, tx, course).await?.is_none() {
        return Ok(());
    }
    if let Some((_, st)) = latest(tx, ctx.tenant, doc_id(course)?, learner).await?
        && st == PAID
    {
        return Ok(());
    }
    if crate::subscriptions::included(k, ctx, tx, course, learner).await? {
        return Ok(());
    }
    Err(match crate::subscriptions::subscribe_url(k, ctx, tx).await? {
        Some(url) => Error::field("course", format!("this course is paid: buy it on its page, or subscribe at {url}")),
        None => Error::field("course", "this course is paid: buy it on its page"),
    })
}

/// What the course page shows of a sale: the price, the learner's purchase while it matters, and
/// whether they can buy it now (`blocked`: what else keeps them from enrolling).
pub(crate) async fn offer(k: &Kernel, ctx: &Ctx, tx: &mut Tx, course: &Doc, enrolled: Option<&Doc>, blocked: bool) -> Result<Option<Value>> {
    let Some((amount, currency)) = price(ctx, tx, course).await? else { return Ok(None) };
    let cid = doc_id(course)?;
    let mut purchase = Value::Null;
    let mut paid = false;
    if let Some((p, status)) = latest(tx, ctx.tenant, cid, &ctx.email).await? {
        paid = status == PAID;
        if status != REFUNDING || enrolled.is_none_or(|e| s(e, "status") == Some(WITHDRAWN)) {
            purchase = view(k, ctx, tx, p).await?;
        }
    }
    let live = enrolled.is_some_and(|e| s(e, "status") != Some(WITHDRAWN));
    let account = terms(tx, ctx.tenant).await?.account;
    let payable = purchase.get("payment_url").is_some_and(|u| !u.is_null());
    Ok(Some(json!({
        "price": tag(amount, currency), "purchase": purchase, "paid": paid,
        "can_buy": !live && !paid && !blocked && account.is_some() && !(purchase.get("status").and_then(Value::as_str) == Some(AWAITING) && payable),
    })))
}

/// A purchase as its learner sees it, with the way to pay (`payment_url`, Payments' page) while it may be paid.
async fn view(k: &Kernel, ctx: &Ctx, tx: &mut Tx, purchase: Uuid) -> Result<Value> {
    let p = load(k, ctx, tx, "LmsCoursePurchase", purchase).await?;
    let payment_url = match id(&p, "payment").filter(|_| s(&p, "status") == Some(AWAITING)) {
        Some(pi) => match read(k, ctx, tx, pi).await {
            Ok(payment) if payable(&payment) => payment.get("pay_url").cloned().filter(|u| !u.is_null()),
            Ok(_) | Err(Error::NotFound(_)) => None,
            Err(e) => return Err(e),
        },
        None => None,
    };
    Ok(json!({
        "id": purchase, "number": p.get("number"), "status": p.get("status"), "amount": p.get("amount"), "paid_at": p.get("paid_at"),
        "payment_url": payment_url,
    }))
}

/// Whether a payment may still be paid: live and not being closed.
fn payable(payment: &Doc) -> bool {
    LIVE.contains(&s(payment, "status").unwrap_or_default()) && payment.get("closing").is_none_or(Value::is_null)
}

/// On courses: the Buy action.
pub struct CourseHook;

#[async_trait]
impl DocHook for CourseHook {
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        if name != "buy" {
            return Ok(None);
        }
        Ok(Some(buy(hc, doc, &codes(params)).await?))
    }
}

/// The promotion codes a buyer gives (`codes`), as ERP reads them.
fn codes(params: &Value) -> Option<String> {
    params.get("codes").and_then(Value::as_str).map(|c| util::cut(c.trim(), 300)).filter(|c| !c.is_empty())
}

/// The per-(course, learner) buy lock of every course given, in ascending course id order (so two buys never wait on each
/// other crosswise), taken before anything is created.
async fn lock_courses(tx: &mut Tx, tenant: Uuid, learner: &str, courses: &[Uuid]) -> Result<()> {
    let mut ids = courses.to_vec();
    ids.sort();
    ids.dedup();
    for cid in ids {
        sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))").bind(format!("lms-buy:{tenant}:{cid}:{learner}")).execute(&mut **tx).await?;
    }
    Ok(())
}

/// Invoices the learner for the course and asks for the invoice through the store; a purchase still
/// awaiting payment is asked for again rather than invoiced twice.
async fn buy(hc: &mut HookCtx<'_>, course: &Doc, codes: &Option<String>) -> Result<Value> {
    let ctx = hc.ctx;
    if ctx.user.is_nil() || !util::is_member(ctx) {
        return Err(Error::Forbidden("sign in with a Learn role to buy a course".into()));
    }
    if price(ctx, hc.tx, course).await?.is_none() {
        return Err(Error::invalid("this course is free: enrol in it"));
    }
    let learner = ctx.email.to_lowercase();
    let cid = doc_id(course)?;
    if !crate::catalog::is_published(course) || !b(course, "self_enrollment") || (ctx.outside && s(course, "visibility") != Some("Public")) {
        return Err(Error::invalid("this course is not on sale: ask an instructor"));
    }
    let missing = enrollment::missing_prerequisites(ctx, hc.tx, course, &learner).await?;
    if !missing.is_empty() {
        return Err(Error::invalid(format!("complete these courses first: {}", missing.join(", "))));
    }
    // One purchase of a course per learner at a time: two presses of Buy wait for each other, and the second finds the first.
    lock_courses(hc.tx, ctx.tenant, &learner, &[cid]).await?;
    let enrolled: Option<String> = sqlx::query_scalar(
        "select status from e_lms_enrollment where tenant_id = $1 and course = $2 and learner = $3 order by coalesce(cycle, 1) desc limit 1",
    )
    .bind(ctx.tenant)
    .bind(cid)
    .bind(&learner)
    .fetch_optional(&mut **hc.tx)
    .await?;
    if enrolled.as_deref().is_some_and(|st| st != WITHDRAWN) {
        return Err(Error::invalid("you are enrolled in this course already"));
    }
    let t = terms(hc.tx, ctx.tenant).await?;
    t.account.ok_or_else(no_account)?;
    let sctx = sys(ctx);
    let purchase = match latest(hc.tx, ctx.tenant, cid, &learner).await? {
        Some((_, st)) if st == PAID => return Err(Error::invalid("you have bought this course: enrol again from its page")),
        Some((p, st)) if st == AWAITING => {
            let bundled: Option<Uuid> = sqlx::query_scalar("select bundle from e_lms_course_purchase where tenant_id = $1 and id = $2")
                .bind(ctx.tenant)
                .bind(p)
                .fetch_one(&mut **hc.tx)
                .await?;
            // Never paid for twice: a bundle being bought gives this course already.
            if bundled.is_some() {
                return Err(Error::invalid(format!("{} is in a bundle you are buying: pay for it there", s(course, "title").unwrap_or_default())));
            }
            again(hc, &[p], &learner, s(course, "title").unwrap_or_default()).await?;
            p
        }
        _ => {
            let name = util::user(hc.tx, ctx.tenant, &learner).await?.map(|u| u.name()).unwrap_or_else(|| learner.clone());
            let mut input = Doc::new();
            set(&mut input, "course", cid.to_string());
            set(&mut input, "learner", learner.clone());
            set(&mut input, "learner_name", name.clone());
            set(&mut input, "status", AWAITING);
            let p = hc.kernel.insert_tx(&sctx, hc.tx, "LmsCoursePurchase", input).await?;
            let p = doc_id(&p)?;
            let inv = invoice(hc, &t, std::slice::from_ref(course), &learner, &name, codes).await?;
            let mut v = Doc::new();
            set(&mut v, "sales_invoice", s(&inv, "id").unwrap_or_default());
            set(&mut v, "amount", money(d(&inv, "grand_total")));
            hc.kernel.set_values_tx(&sctx, hc.tx, "LmsCoursePurchase", p, v).await?;
            ask_for(hc, &inv, &[p], &learner, &format!("Course: {}", s(course, "title").unwrap_or_default())).await?;
            p
        }
    };
    Ok(json!({"purchase": view(hc.kernel, ctx, hc.tx, purchase).await?}))
}

/// A submitted invoice of the courses to the learner's customer (the one ERP finds or makes for a
/// person's address), on the Learn channel with the codes they gave: ERP's promotions price it (a
/// code that cannot be used refuses the purchase).
async fn invoice(hc: &mut HookCtx<'_>, t: &Terms, courses: &[Doc], learner: &str, name: &str, codes: &Option<String>) -> Result<Doc> {
    let sctx = sys(hc.ctx);
    let company = t.company.ok_or_else(|| Error::invalid("courses cannot be bought yet: set the selling company in Learn Settings"))?;
    let mut lines = Vec::with_capacity(courses.len());
    for course in courses {
        let item = id(course, "lpay_item").ok_or_else(|| Error::invalid("this course has a price but no item to invoice it as"))?;
        lines.push(json!({"item": item.to_string(), "qty": "1", "price_list_rate": money(d(course, "lpay_price")), "discount_percent": "0",
                          "description": format!("Course: {}", s(course, "title").unwrap_or_default())}));
    }
    let currency: Uuid = sqlx::query_scalar("select default_currency from e_company where tenant_id = $1 and id = $2")
        .bind(hc.ctx.tenant)
        .bind(company)
        .fetch_optional(&mut **hc.tx)
        .await?
        .flatten()
        .ok_or_else(|| Error::invalid("the selling company in Learn Settings has no currency"))?;
    let (customer, _) = ferrum_app_erp::portal::customer_for(hc.kernel, &sctx, hc.tx, name, Some(learner), None).await?;
    let mut input = Doc::new();
    set(&mut input, "company", company.to_string());
    set(&mut input, "customer", customer.to_string());
    set(&mut input, "currency", currency.to_string());
    set(&mut input, "items", Value::Array(lines));
    set(&mut input, "channel", CHANNEL);
    if let Some(c) = codes {
        set(&mut input, "promotion_codes", c.as_str());
    }
    let titles: Vec<&str> = courses.iter().filter_map(|c| s(c, "title")).collect();
    set(&mut input, "remarks", format!("Course {} for {learner}", titles.join(", ")));
    let draft = hc.kernel.insert_tx(&sctx, hc.tx, "SalesInvoice", input).await?;
    let inv = doc_id(&draft)?;
    hc.kernel.submit_tx(&sctx, hc.tx, "SalesInvoice", inv, None).await?;
    get(hc.kernel, &sctx, hc.tx, "SalesInvoice", inv).await
}

/// Asks Payments for what is outstanding on the purchases' invoice (a bundle's courses share one) as a payment of the
/// account Learn Settings name, and links it to each purchase. Key `course:{source}:{n}`: the lowest purchase of the
/// invoice and how many payments it has had (0 first; a new number only after the earlier one ended).
async fn ask_for(hc: &mut HookCtx<'_>, inv: &Doc, purchases: &[Uuid], learner: &str, description: &str) -> Result<()> {
    let sctx = sys(hc.ctx);
    let account = terms(hc.tx, hc.ctx.tenant).await?.account.ok_or_else(no_account)?;
    // Nothing owed on it: Payments is not asked; this refusal keeps its own words.
    if d(inv, "outstanding_amount") <= Decimal::ZERO {
        return Err(Error::invalid("nothing is outstanding on this purchase's invoice"));
    }
    let source = *purchases.iter().min().ok_or_else(|| Error::internal("a payment for no purchase"))?;
    let had = payments_of(hc.kernel, hc.ctx, hc.tx, source).await?;
    let name = util::user(hc.tx, hc.ctx.tenant, learner).await?.map(|u| u.name()).unwrap_or_else(|| learner.to_string());
    let values = json!({
        "account": account, "invoice": doc_id(inv)?, "amount": money(d(inv, "outstanding_amount")),
        "description": util::cut(description, 200), "customer": inv.get("customer"),
        "source_entity": "LmsCoursePurchase", "source_id": source.to_string(), "purpose": PURPOSE,
        "payer_email": learner, "payer_name": name,
    });
    let payment = made(&call(hc.kernel, hc.ctx, hc.tx, CREATE, json!({"values": values}), format!("course:{source}:{had}")).await?, "id")?;
    for p in purchases {
        let mut v = Doc::new();
        set(&mut v, "payment", payment.to_string());
        hc.kernel.set_values_tx(&sctx, hc.tx, "LmsCoursePurchase", *p, v).await?;
    }
    Ok(())
}

/// Purchases still awaiting payment bought again: their payment, read now (locked), is answered while it may be paid;
/// one that ended is asked for again on the same invoice; one taken is followed (the purchases become Paid).
async fn again(hc: &mut HookCtx<'_>, purchases: &[Uuid], learner: &str, what: &str) -> Result<()> {
    let sctx = sys(hc.ctx);
    let first = *purchases.iter().min().ok_or_else(|| Error::internal("no purchase"))?;
    let doc = hc.kernel.get_tx(&sctx, hc.tx, "LmsCoursePurchase", first, true).await?;
    // Read again under the row lock the payment's events take: cancelled or paid meanwhile, there is nothing to ask for.
    if s(&doc, "status") != Some(AWAITING) {
        return Ok(());
    }
    let invoice = id(&doc, "sales_invoice").ok_or_else(|| Error::internal("a purchase without its invoice"))?;
    let status = match id(&doc, "payment") {
        Some(pi) => {
            let payment = read(hc.kernel, hc.ctx, hc.tx, pi).await?;
            if payable(&payment) {
                return Ok(());
            }
            s(&payment, "status").unwrap_or_default().to_string()
        }
        None => "Voided".to_string(),
    };
    if ENDED.contains(&status.as_str()) {
        let inv = get(hc.kernel, &sctx, hc.tx, "SalesInvoice", invoice).await?;
        let description = if purchases.len() > 1 { format!("Courses: {what}") } else { format!("Course: {what}") };
        return ask_for(hc, &inv, purchases, learner, &description).await;
    }
    follow(hc.kernel, hc.ctx, hc.tx, first).await
}

/// Brings the purchases of `source`'s invoice in step with their payment as it reads now (all locked, in `tx`): taken,
/// each purchase awaiting it is Paid and its learner enrolled (each course once); ended, each is Cancelled and the invoice
/// cancelled while nothing of it is paid; taken for purchases already cancelled (a late payment), all of it goes back.
pub(crate) async fn follow(k: &Kernel, ctx: &Ctx, tx: &mut Tx, source: Uuid) -> Result<()> {
    let sctx = sys(ctx);
    let invoice: Option<Option<Uuid>> = sqlx::query_scalar("select sales_invoice from e_lms_course_purchase where tenant_id = $1 and id = $2")
        .bind(ctx.tenant)
        .bind(source)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(Some(invoice)) = invoice else { return Ok(()) };
    let purchases: Vec<(Uuid, Uuid, String, String, Option<Uuid>, Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
        "select id, course, learner, status, enrollment, payment, payment_refund from e_lms_course_purchase where tenant_id = $1 and sales_invoice = $2 \
         order by id for update",
    )
    .bind(ctx.tenant)
    .bind(invoice)
    .fetch_all(&mut **tx)
    .await?;
    let Some(pi) = purchases.iter().find_map(|p| p.5) else { return Ok(()) };
    let payment = read(k, ctx, tx, pi).await?;
    let status = s(&payment, "status").unwrap_or_default();
    // Money taken after the payment had ended (`late`) is not a payment of the purchase: Payments gives it back itself.
    let paid = status == "Captured" && !b(&payment, "late");
    if paid {
        let mut late = Vec::new();
        for (purchase, course, learner, st, enrolment, _, refunded) in &purchases {
            if st == AWAITING {
                let mut v = Doc::new();
                set(&mut v, "status", PAID);
                set(&mut v, "paid_at", util::ts(util::now()));
                k.set_values_tx(&sctx, tx, "LmsCoursePurchase", *purchase, v).await?;
                // Each course once: a purchase that has its enrolment already is skipped.
                if enrolment.is_none() {
                    enrol(k, ctx, tx, *purchase, *course, learner).await?;
                }
            } else if st == CANCELLED && refunded.is_none() {
                late.push(*purchase);
            }
        }
        if !late.is_empty() {
            give_back(k, ctx, tx, &late, pi, &payment).await?;
        }
        // All of it given back through Payments (a person there refunded it, not a withdrawal here): the access ends.
        let taken = d(&payment, "captured_amount");
        if taken > Decimal::ZERO && d(&payment, "refunded_amount") >= taken {
            end_access(k, ctx, tx, invoice, None).await?;
        }
    } else if LIVE.contains(&status) && d(&payment, "captured_amount") <= Decimal::ZERO {
        // A capture taken back (`intent_capture_reversed`): the money is gone, so the access ends as for a refund of all
        // of it, once (only purchases still Paid), and the reopened payment is voided so it is not taken again.
        // A later capture of the same payment taken back again is voided again: each void's key carries its attempt.
        let ended = end_access(k, ctx, tx, invoice, None).await?;
        let first = purchases.iter().map(|p| p.0).min().unwrap_or(source);
        let voids: i64 = sqlx::query_scalar("select coalesce(payment_voids, 0)::bigint from e_lms_course_purchase where tenant_id = $1 and id = $2")
            .bind(ctx.tenant)
            .bind(first)
            .fetch_one(&mut **tx)
            .await?;
        let closing = payment.get("closing").is_some_and(|c| !c.is_null());
        if (ended > 0 || voids > 0) && !closing {
            let key = if voids == 0 { format!("course-void:{first}") } else { format!("course-void:{first}:{voids}") };
            let reason = "Its capture was taken back: the course's access ended";
            call(k, ctx, tx, VOID, json!({"id": pi, "params": {"reason": reason}}), key).await?;
            let mut v = Doc::new();
            set(&mut v, "payment_voids", voids + 1);
            k.set_values_tx(&sctx, tx, "LmsCoursePurchase", first, v).await?;
        }
    } else if ENDED.contains(&status) || status == "Captured" {
        let mut cancelled = false;
        for (purchase, _, _, st, _, _, _) in &purchases {
            if st == AWAITING {
                let mut v = Doc::new();
                set(&mut v, "status", CANCELLED);
                k.set_values_tx(&sctx, tx, "LmsCoursePurchase", *purchase, v).await?;
                cancelled = true;
            }
        }
        if cancelled {
            cancel_unpaid(k, &elevated(ctx), tx, invoice).await?;
        }
    }
    Ok(())
}

/// A payment taken for purchases already cancelled (it arrived late): all of it is asked back, approved by Learn where
/// an administrator granted it that, and the learner told.
async fn give_back(k: &Kernel, ctx: &Ctx, tx: &mut Tx, purchases: &[Uuid], pi: Uuid, payment: &Doc) -> Result<()> {
    let sctx = sys(ctx);
    let first = *purchases.iter().min().ok_or_else(|| Error::internal("no purchase"))?;
    let p = k.get_tx(&sctx, tx, "LmsCoursePurchase", first, true).await?;
    let amount = d(payment, "captured_amount");
    if amount <= Decimal::ZERO {
        return Ok(());
    }
    let title: String = sqlx::query_scalar("select title from e_lms_course where tenant_id = $1 and id = $2")
        .bind(ctx.tenant)
        .bind(id(&p, "course"))
        .fetch_optional(&mut **tx)
        .await?
        .unwrap_or_default();
    let note = format!("The payment for {title} arrived after the purchase was cancelled");
    let back = refund(k, ctx, tx, "course-late-refund", first, pi, amount, None, &note, true).await?;
    for purchase in purchases {
        let mut v = Doc::new();
        set(&mut v, "payment_refund", back.to_string());
        k.set_values_tx(&sctx, tx, "LmsCoursePurchase", *purchase, v).await?;
    }
    let n = Notice {
        title: format!("Your payment for {title} goes back"),
        body: format!(
            "Your payment for {title} arrived after the purchase was cancelled, so all of it goes back to you. Buy the course again from its page to take it."
        ),
        entity: "LmsCoursePurchase",
        record: first,
    };
    notice::send(k, ctx, tx, &[s(&p, "learner").unwrap_or_default().to_string()], &n).await?;
    Ok(())
}

/// The purchases' invoice cancelled while nothing of it is paid (a payment that ended).
async fn cancel_unpaid(k: &Kernel, engine: &Ctx, tx: &mut Tx, invoice: Uuid) -> Result<()> {
    let inv = k.get_tx(&sys(engine), tx, "SalesInvoice", invoice, true).await?;
    if inv.get("docstatus").and_then(Value::as_i64) == Some(1) && d(&inv, "outstanding_amount") == d(&inv, "grand_total") {
        k.cancel_tx(engine, tx, "SalesInvoice", invoice, None).await?;
    }
    Ok(())
}

/// A purchase paid: its learner enrolled (again, if they had withdrawn), and the enrolment kept on it.
async fn enrol(k: &Kernel, ctx: &Ctx, tx: &mut Tx, purchase: Uuid, course: Uuid, learner: &str) -> Result<()> {
    let engine = elevated(ctx);
    let sctx = sys(ctx);
    let enrolment = match enrollment::try_enroll(k, &engine, tx, course, learner, None).await? {
        Outcome::Enrolled(e) => Some(doc_id(&e)?),
        Outcome::Already(e) => {
            let eid: Uuid = e["id"].as_str().and_then(|v| v.parse().ok()).ok_or_else(|| Error::internal("enrolment without id"))?;
            if e["status"] == json!(WITHDRAWN) {
                let mut back = Doc::new();
                set(&mut back, "status", ACTIVE);
                k.update_tx(&engine, tx, "LmsEnrollment", eid, back, None).await?;
                let fresh = util::load_locked(k, ctx, tx, "LmsEnrollment", eid).await?;
                enrollment::refresh(k, ctx, tx, &fresh, None).await?;
            }
            Some(eid)
        }
        Outcome::Refused(why) => {
            // Paid but not enrolled (the learner's account was closed meanwhile): a person settles it.
            tracing::warn!(tenant = %ctx.tenant, %purchase, "a paid course could not enrol its learner: {why}");
            None
        }
    };
    if let Some(e) = enrolment {
        let mut v = Doc::new();
        set(&mut v, "enrollment", e.to_string());
        k.set_values_tx(&sctx, tx, "LmsCoursePurchase", purchase, v).await?;
    }
    Ok(())
}

/// A refund Learn asked, read back from Payments (the event is a hint): failed or declined there, each purchase still
/// waiting for it is `Refund Failed` with Payments' reason, under its row lock, and an LMS manager may ask it again.
async fn refund_heard(k: &Kernel, ctx: &Ctx, tx: &mut Tx, rf: Uuid) -> Result<()> {
    let read = k.call_tx(&crate::keys::handle(k)?, &sys(ctx), tx, &Invocation::new(REFUND_READ, json!({"id": rf}))).await?.result;
    let status = read.get("status").and_then(Value::as_str).unwrap_or_default();
    if !matches!(status, "Failed" | "Declined") {
        return Ok(());
    }
    let why = ["failure_reason", "last_refusal"]
        .iter()
        .find_map(|f| read.get(*f).and_then(Value::as_str).filter(|v| !v.trim().is_empty()))
        .map_or_else(|| format!("the refund was {}", status.to_lowercase()), |v| util::cut(v, 1000));
    let waiting: Vec<Uuid> = sqlx::query_scalar(
        "select id from e_lms_course_purchase where tenant_id = $1 and payment_refund = $2 and status = 'Refund Requested' order by id for update",
    )
    .bind(ctx.tenant)
    .bind(rf)
    .fetch_all(&mut **tx)
    .await?;
    for purchase in waiting {
        let mut v = Doc::new();
        set(&mut v, "status", REFUND_FAILED);
        set(&mut v, "refund_failure", why.as_str());
        k.set_values_tx(&sys(ctx), tx, "LmsCoursePurchase", purchase, v).await?;
    }
    Ok(())
}

/// On purchases: Ask Refund Again, after a refund failed in Payments (an LMS manager's decision).
pub struct PurchaseHook;

#[async_trait]
impl DocHook for PurchaseHook {
    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        if name != "refund_again" {
            return Ok(None);
        }
        let purchase = doc_id(doc)?;
        let sctx = sys(hc.ctx);
        let p = hc.kernel.get_tx(&sctx, hc.tx, "LmsCoursePurchase", purchase, true).await?;
        if s(&p, "status") != Some(REFUND_FAILED) {
            return Err(Error::invalid("only a purchase whose refund failed is refunded again"));
        }
        let (Some(pi), Some(failed)) = (id(&p, "payment"), id(&p, "payment_refund")) else {
            return Err(Error::invalid("this purchase has no refund to ask again"));
        };
        let old = hc.kernel.call_tx(&crate::keys::handle(hc.kernel)?, &sctx, hc.tx, &Invocation::new(REFUND_READ, json!({"id": failed}))).await?.result;
        // The attempt is in the key: the first ask was `course-refund:{purchase}`, the n-th is `course-refund:{n}:{purchase}`.
        let attempt = p.get("refund_attempts").and_then(Value::as_i64).unwrap_or(1).max(1) + 1;
        let note = format!("Asked again after a refund that failed: {}", s(&p, "refund_failure").unwrap_or_default());
        let step = format!("course-refund:{attempt}");
        let back = refund(hc.kernel, hc.ctx, hc.tx, &step, purchase, pi, d(&old, "amount"), id(&p, "credit_note"), &note, false).await?;
        let mut v = Doc::new();
        set(&mut v, "status", REFUNDING);
        set(&mut v, "payment_refund", back.to_string());
        set(&mut v, "refund_failure", Value::Null);
        set(&mut v, "refund_attempts", attempt);
        hc.kernel.set_values_tx(&sctx, hc.tx, "LmsCoursePurchase", purchase, v).await?;
        Ok(Some(json!({"refund": back, "status": REFUNDING})))
    }
}

/// Payments' events about course payments: claimed once each, then the payment read and the purchases followed (never by
/// the event's own topic: it is a hint).
pub struct CoursePayments;

#[async_trait]
impl EventSink for CoursePayments {
    fn name(&self) -> &'static str {
        "course_payments"
    }

    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        let topic = ev.topic.strip_prefix("payments.").unwrap_or_default();
        let ours = ev.payload.get("source_entity").and_then(Value::as_str) == Some("LmsCoursePurchase")
            && ev.payload.get("purpose").and_then(Value::as_str) == Some(PURPOSE);
        if !ours
            || !matches!(
                topic,
                "intent_captured" | "intent_capture_reversed" | "intent_voided" | "intent_expired" | "intent_failed" | "refund_succeeded" | "refund_failed"
            )
        {
            return Ok(());
        }
        let Some(source) = ev.payload.get("source_id").and_then(Value::as_str).and_then(|v| v.parse::<Uuid>().ok()) else { return Ok(()) };
        let schema = k.registry.schema(ev.tenant_id).await?;
        if !schema.packages.iter().any(|p| p == PACKAGE) {
            return Ok(());
        }
        let ctx = Ctx::system(ev.tenant_id, schema);
        ferrum_kernel::with_retry(|| async {
            let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
            if outbox::first_time(&mut tx, ev.tenant_id, CONSUMER, ev.id).await? {
                match ev.payload.get("refund").and_then(Value::as_str).and_then(|v| v.parse::<Uuid>().ok()).filter(|_| topic == "refund_failed") {
                    Some(rf) => refund_heard(k, &ctx, &mut tx, rf).await?,
                    None => follow(k, &ctx, &mut tx, source).await?,
                }
            }
            tx.commit().await?;
            Ok(())
        })
        .await
    }
}

/// On sales invoices: a credit note against a course's invoice made in the store (the store's own
/// refund) ends the access it paid for. The learner's enrolment is withdrawn, progress kept; a
/// withdrawal Learn refunded itself has withdrawn it already.
pub struct ReturnHook;

#[async_trait]
impl DocHook for ReturnHook {
    async fn on_submit(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let Some(original) = id(doc, "return_against").filter(|_| b(doc, "is_return")) else { return Ok(()) };
        end_access(hc.kernel, hc.ctx, hc.tx, original, s(doc, "id").map(str::to_string)).await.map(|_| ())
    }
}

/// The money for the purchases of `invoice` came back (a credit note against it, or a refund of all of it in Payments):
/// each purchase still Paid becomes Refund Requested (with the credit note, when one) and its enrolment is withdrawn,
/// progress kept. Under the purchases' row locks, the ones `follow` and a withdrawal take: once, whoever comes second.
async fn end_access(k: &Kernel, ctx: &Ctx, tx: &mut Tx, invoice: Uuid, credit_note: Option<String>) -> Result<usize> {
    let found: Vec<(Uuid, Option<Uuid>)> = sqlx::query_as(
        "select id, enrollment from e_lms_course_purchase where tenant_id = $1 and sales_invoice = $2 and status = 'Paid' order by id for update",
    )
    .bind(ctx.tenant)
    .bind(invoice)
    .fetch_all(&mut **tx)
    .await?;
    let sctx = sys(ctx);
    let ended = found.len();
    for (purchase, enrolment) in found {
        let mut v = Doc::new();
        set(&mut v, "status", REFUNDING);
        if let Some(note) = &credit_note {
            set(&mut v, "credit_note", note.as_str());
        }
        k.set_values_tx(&sctx, tx, "LmsCoursePurchase", purchase, v).await?;
        if let Some(e) = enrolment {
            let status: Option<String> = sqlx::query_scalar("select status from e_lms_enrollment where tenant_id = $1 and id = $2")
                .bind(ctx.tenant)
                .bind(e)
                .fetch_optional(&mut **tx)
                .await?;
            if status.as_deref() == Some(ACTIVE) {
                let mut w = Doc::new();
                set(&mut w, "status", WITHDRAWN);
                k.update_tx(&elevated(ctx), tx, "LmsEnrollment", e, w, None).await?;
            }
        }
    }
    Ok(ended)
}

/// On enrolments: withdrawing from a paid course within the refund period gives the price back.
pub struct EnrollmentHook;

#[async_trait]
impl DocHook for EnrollmentHook {
    async fn after_save(&self, hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>) -> Result<()> {
        let Some(old) = old else { return Ok(()) };
        if s(doc, "status") != Some(WITHDRAWN) || s(old, "status") != Some(ACTIVE) {
            return Ok(());
        }
        let (Some(course), Some(learner)) = (id(doc, "course"), s(doc, "learner")) else { return Ok(()) };
        let Some((purchase, status)) = latest(hc.tx, hc.ctx.tenant, course, learner).await? else { return Ok(()) };
        if status != PAID {
            return Ok(());
        }
        let sctx = sys(hc.ctx);
        let p = hc.kernel.get_tx(&sctx, hc.tx, "LmsCoursePurchase", purchase, true).await?;
        // Read again under the row lock: refunded meanwhile (a credit note, a refund in Payments), nothing is asked twice.
        if s(&p, "status") != Some(PAID) {
            return Ok(());
        }
        if id(&p, "bundle").is_some() {
            // A bundle is sold at one price: the store refunds it whole (a credit note withdraws its courses).
            return Ok(());
        }
        let t = terms(hc.tx, hc.ctx.tenant).await?;
        let paid_at = util::time(&p, "paid_at").ok_or_else(|| Error::internal("a paid purchase without its time"))?;
        if !refundable(paid_at, util::now(), t.refund_days) {
            return Ok(());
        }
        let (Some(pi), Some(invoice)) = (id(&p, "payment"), id(&p, "sales_invoice")) else { return Ok(()) };
        let inv = get(hc.kernel, &sctx, hc.tx, "SalesInvoice", invoice).await?;
        let note = credit(hc, &inv).await?;
        let paid = d(&p, "amount");
        let owed_back = (-d(&note, "outstanding_amount")).max(Decimal::ZERO).min(paid);
        let mut v = Doc::new();
        set(&mut v, "status", REFUNDING);
        set(&mut v, "credit_note", s(&note, "id").unwrap_or_default());
        if owed_back > Decimal::ZERO {
            let title: String = sqlx::query_scalar("select title from e_lms_course where tenant_id = $1 and id = $2")
                .bind(hc.ctx.tenant)
                .bind(course)
                .fetch_optional(&mut **hc.tx)
                .await?
                .unwrap_or_default();
            let why = format!("Withdrew from {title} within {} days", t.refund_days);
            let back = refund(hc.kernel, hc.ctx, hc.tx, "course-refund", purchase, pi, owed_back, id(&note, "id"), &why, false).await?;
            set(&mut v, "payment_refund", back.to_string());
        }
        hc.kernel.set_values_tx(&sctx, hc.tx, "LmsCoursePurchase", purchase, v).await
    }
}

/// Whether a course paid at `paid_at` is refunded when its learner withdraws at `now`: within
/// `days` of paying (0: never).
pub fn refundable(paid_at: DateTime<Utc>, now: DateTime<Utc>, days: i64) -> bool {
    days > 0 && now < paid_at + Duration::days(days)
}

/// A submitted credit note for the whole of `inv`, made by ERP's own Create Credit Note (each line's
/// promotion share comes back with it, so the credit is what was paid).
async fn credit(hc: &mut HookCtx<'_>, inv: &Doc) -> Result<Doc> {
    let sctx = sys(hc.ctx);
    let made = hc.kernel.run_action_tx(&sctx, hc.tx, "SalesInvoice", doc_id(inv)?, "make_credit_note", &json!({})).await?;
    let note = made["id"].as_str().and_then(|v| v.parse::<Uuid>().ok()).ok_or_else(|| Error::internal("no credit note was made"))?;
    let mut remarks = Doc::new();
    set(&mut remarks, "remarks", format!("Course refunded: credit of {}", s(inv, "number").unwrap_or_default()));
    hc.kernel.set_values_tx(&sctx, hc.tx, "SalesInvoice", note, remarks).await?;
    hc.kernel.submit_tx(&sctx, hc.tx, "SalesInvoice", note, None).await?;
    get(hc.kernel, &sctx, hc.tx, "SalesInvoice", note).await
}

/// Upkeep of course payments, for a workspace with Paid Courses: every purchase awaiting a payment is followed by
/// reading it (one per invoice), so a lost event changes nothing. First, the upgrade step: purchases of before Payments
/// (the old `payment_request` link, no payment) that still wait are cancelled once, with their invoice while unpaid:
/// their old requests can no longer be paid.
pub(crate) async fn upkeep(k: &Kernel, ctx: &Ctx) -> Result<usize> {
    if !installed(ctx) {
        return Ok(0);
    }
    let mut done = old_purchases(k, ctx).await?;
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let due: Vec<Uuid> = sqlx::query_scalar(
        "select min(id::text)::uuid from e_lms_course_purchase where tenant_id = $1 and status = 'Awaiting Payment' and payment is not null \
         group by sales_invoice order by 1 limit 200",
    )
    .bind(ctx.tenant)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    for source in due {
        ferrum_kernel::with_retry(|| async {
            let mut tx = k.db.tenant_tx(ctx.tenant).await?;
            follow(k, ctx, &mut tx, source).await?;
            tx.commit().await?;
            Ok(())
        })
        .await?;
        done += 1;
    }
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let asked: Vec<Uuid> = sqlx::query_scalar(
        "select distinct payment_refund from e_lms_course_purchase where tenant_id = $1 and status = 'Refund Requested' and payment_refund is not null limit 200",
    )
    .bind(ctx.tenant)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    for rf in asked {
        ferrum_kernel::with_retry(|| async {
            let mut tx = k.db.tenant_tx(ctx.tenant).await?;
            refund_heard(k, ctx, &mut tx, rf).await?;
            tx.commit().await?;
            Ok(())
        })
        .await?;
        done += 1;
    }
    Ok(done)
}

/// The upgrade step: purchases awaiting an old Commerce request (a column the platform keeps after the field went) and no
/// payment are cancelled, each once, with their invoice while nothing of it is paid.
async fn old_purchases(k: &Kernel, ctx: &Ctx) -> Result<usize> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let old: bool = sqlx::query_scalar(
        "select exists (select 1 from information_schema.columns where table_schema = current_schema() and table_name = 'e_lms_course_purchase' \
         and column_name = 'payment_request')",
    )
    .fetch_one(&mut *tx)
    .await?;
    let ids: Vec<(Uuid, Option<Uuid>)> = if old {
        sqlx::query_as(
            "select id, sales_invoice from e_lms_course_purchase where tenant_id = $1 and status = 'Awaiting Payment' and payment_request is not null \
             and payment is null order by id limit 200",
        )
        .bind(ctx.tenant)
        .fetch_all(&mut *tx)
        .await?
    } else {
        vec![]
    };
    tx.commit().await?;
    let engine = elevated(ctx);
    for (purchase, invoice) in &ids {
        let mut tx = k.db.tenant_tx(ctx.tenant).await?;
        let p = k.get_tx(ctx, &mut tx, "LmsCoursePurchase", *purchase, true).await?;
        if s(&p, "status") == Some(AWAITING) {
            let mut v = Doc::new();
            set(&mut v, "status", CANCELLED);
            k.set_values_tx(ctx, &mut tx, "LmsCoursePurchase", *purchase, v).await?;
            if let Some(inv) = invoice {
                cancel_unpaid(k, &engine, &mut tx, *inv).await?;
            }
        }
        tx.commit().await?;
    }
    Ok(ids.len())
}

// ───────────────────────────── bundles ─────────────────────────────

/// On course bundles: the promotion that prices them, and their Buy action.
pub struct BundleHook;

#[async_trait]
impl DocHook for BundleHook {
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        let Some(promotion) = id(doc, "promotion") else { return Ok(()) };
        let p = get(hc.kernel, &sys(hc.ctx), hc.tx, "Promotion", promotion).await?;
        if s(&p, "gives") != Some("Bundle Price") {
            return Err(Error::field("promotion", "must give a Bundle Price"));
        }
        let held: Vec<Uuid> = rows(&p, "bundle_items").iter().filter_map(|r| id(r, "item")).collect();
        for row in rows(doc, "courses") {
            let Some(course) = id(&row, "course") else { continue };
            let c = load(hc.kernel, hc.ctx, hc.tx, "LmsCourse", course).await?;
            let title = s(&c, "title").unwrap_or_default().to_string();
            match id(&c, "lpay_item") {
                Some(item) if d(&c, "lpay_price") > Decimal::ZERO && held.contains(&item) => {}
                Some(_) if d(&c, "lpay_price") > Decimal::ZERO => {
                    return Err(Error::field("promotion", format!("its bundle does not hold {title}'s item")));
                }
                _ => return Err(Error::field("courses", format!("{title} is not a paid course"))),
            }
        }
        doc.insert("price".into(), money(d(&p, "amount")));
        Ok(())
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        if name != "buy" {
            return Ok(None);
        }
        Ok(Some(buy_bundle(hc, doc, &codes(params)).await?))
    }
}

/// Invoices every course of the bundle on one invoice (the bundle's promotion prices it) and asks for
/// it once; each course gets its purchase, and the payment enrols the learner in each. A learner who
/// has one of the courses already, or is paying for one, buys the others one by one.
async fn buy_bundle(hc: &mut HookCtx<'_>, bundle: &Doc, codes: &Option<String>) -> Result<Value> {
    let ctx = hc.ctx;
    if ctx.user.is_nil() || !util::is_member(ctx) {
        return Err(Error::Forbidden("sign in with a Learn role to buy a course".into()));
    }
    if !b(bundle, "on_sale") {
        return Err(Error::invalid("this bundle is not on sale"));
    }
    let me = doc_id(bundle)?;
    let learner = ctx.email.to_lowercase();
    let t = terms(hc.tx, ctx.tenant).await?;
    t.account.ok_or_else(no_account)?;
    let sctx = sys(ctx);
    let title = s(bundle, "title").unwrap_or_default().to_string();
    // The lock a single Buy of each of its courses takes: a bundle and a course of it bought alone meet, and the second finds
    // the first's purchase (refused below, never paid for twice); two presses of the bundle's Buy likewise.
    let gives: Vec<Uuid> = rows(bundle, "courses").iter().filter_map(|r| id(r, "course")).collect();
    lock_courses(hc.tx, ctx.tenant, &learner, &gives).await?;
    // Still awaiting payment: the same payment is answered, or the same invoice asked for again.
    let waiting: Vec<Uuid> = sqlx::query_scalar(
        "select id from e_lms_course_purchase where tenant_id = $1 and bundle = $2 and lower(learner) = $3 \
         and status = 'Awaiting Payment' order by id for update",
    )
    .bind(ctx.tenant)
    .bind(me)
    .bind(&learner)
    .fetch_all(&mut **hc.tx)
    .await?;
    if !waiting.is_empty() {
        again(hc, &waiting, &learner, &title).await?;
        return bundle_view(hc.kernel, ctx, hc.tx, &waiting).await;
    }
    let mut courses = Vec::new();
    for row in rows(bundle, "courses") {
        let Some(cid) = id(&row, "course") else { continue };
        let course = load(hc.kernel, ctx, hc.tx, "LmsCourse", cid).await?;
        let title = s(&course, "title").unwrap_or_default().to_string();
        if !crate::catalog::is_published(&course) || !b(&course, "self_enrollment") || (ctx.outside && s(&course, "visibility") != Some("Public")) {
            return Err(Error::invalid(format!("{title} is not on sale: ask an instructor")));
        }
        let missing = enrollment::missing_prerequisites(ctx, hc.tx, &course, &learner).await?;
        if !missing.is_empty() {
            return Err(Error::invalid(format!("{title}: complete these courses first: {}", missing.join(", "))));
        }
        let enrolled: Option<String> = sqlx::query_scalar(
            "select status from e_lms_enrollment where tenant_id = $1 and course = $2 and learner = $3 order by coalesce(cycle, 1) desc limit 1",
        )
        .bind(ctx.tenant)
        .bind(cid)
        .bind(&learner)
        .fetch_optional(&mut **hc.tx)
        .await?;
        let bought = latest(hc.tx, ctx.tenant, cid, &learner).await?.is_some_and(|(_, st)| st == PAID || st == AWAITING);
        if enrolled.as_deref().is_some_and(|st| st != WITHDRAWN) || bought {
            return Err(Error::invalid(format!("you have {title} already: buy the other courses one by one")));
        }
        courses.push(course);
    }
    if courses.is_empty() {
        return Err(Error::invalid("this bundle holds no courses"));
    }
    let name = util::user(hc.tx, ctx.tenant, &learner).await?.map(|u| u.name()).unwrap_or_else(|| learner.clone());
    let inv = invoice(hc, &t, &courses, &learner, &name, codes).await?;
    let total = d(&inv, "grand_total");
    let shares = split(total, &courses.iter().map(|c| d(c, "lpay_price")).collect::<Vec<_>>());
    let mut ids = Vec::with_capacity(courses.len());
    for (course, share) in courses.iter().zip(shares) {
        let mut input = Doc::new();
        set(&mut input, "course", s(course, "id").unwrap_or_default());
        set(&mut input, "learner", learner.clone());
        set(&mut input, "learner_name", name.clone());
        set(&mut input, "status", AWAITING);
        set(&mut input, "bundle", me.to_string());
        set(&mut input, "sales_invoice", s(&inv, "id").unwrap_or_default());
        set(&mut input, "amount", money(share));
        ids.push(doc_id(&hc.kernel.insert_tx(&sctx, hc.tx, "LmsCoursePurchase", input).await?)?);
    }
    ask_for(hc, &inv, &ids, &learner, &format!("Courses: {title}")).await?;
    bundle_view(hc.kernel, ctx, hc.tx, &ids).await
}

async fn bundle_view(k: &Kernel, ctx: &Ctx, tx: &mut Tx, purchases: &[Uuid]) -> Result<Value> {
    let mut out = Vec::with_capacity(purchases.len());
    for p in purchases {
        out.push(view(k, ctx, tx, *p).await?);
    }
    Ok(json!({"purchases": out}))
}

/// `total` shared out in proportion to `weights`, to the cent, the last share taking what rounding
/// leaves so the shares add up to `total` exactly.
pub fn split(total: Decimal, weights: &[Decimal]) -> Vec<Decimal> {
    let sum: Decimal = weights.iter().copied().sum();
    let mut out = Vec::with_capacity(weights.len());
    let mut given = Decimal::ZERO;
    for (i, w) in weights.iter().enumerate() {
        let share = if i + 1 == weights.len() {
            total - given
        } else if sum.is_zero() {
            Decimal::ZERO
        } else {
            (total * *w / sum).round_dp_with_strategy(2, rust_decimal::RoundingStrategy::MidpointAwayFromZero)
        };
        given += share;
        out.push(share);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{refundable, split};
    use chrono::{DateTime, Utc};

    #[test]
    fn refunds_only_within_the_period() {
        let at = |t: &str| DateTime::parse_from_rfc3339(t).unwrap().with_timezone(&Utc);
        let paid = at("2026-11-01T10:00:00Z");
        assert!(refundable(paid, at("2026-11-15T09:59:59Z"), 14));
        assert!(!refundable(paid, at("2026-11-15T10:00:00Z"), 14), "fourteen days to the second");
        assert!(!refundable(paid, at("2026-11-01T10:00:01Z"), 0), "no refund period");
    }

    #[test]
    fn bundle_prices_are_shared_to_the_cent() {
        let n = |v: &str| v.parse::<rust_decimal::Decimal>().unwrap();
        assert_eq!(split(n("100"), &[n("1"), n("1"), n("1")]), vec![n("33.33"), n("33.33"), n("33.34")]);
        assert_eq!(split(n("2000"), &[n("1500"), n("1000")]), vec![n("1200"), n("800")]);
        assert_eq!(split(n("10"), &[n("0"), n("0")]), vec![n("0"), n("10")], "nothing to weigh by: the last takes it");
    }
}
