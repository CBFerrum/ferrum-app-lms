// A peer review: the work given to the reviewer (text and file), what they write about it and, once sent, what they
// sent. The page reads Learn's own `reviews/{id}` route (a reviewer has no right on the submission itself), and
// that is where anonymity is kept: a name appears only when the server sent one.

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, useState } from "react";
import { Link, useNavigate, useParams } from "react-router";
import { ApiError, errorMessage, t, isolate } from "@ferrum/client";
import { Alert, Badge, Button, confirmDialog, EmptyState, Field, PageHead, PageLoading, PageStack, toast, useShellTitle } from "@ferrum/kit";
import { getReview, getReviews, keys, sendReview } from "./api";
import { Glyph } from "./Glyph";
import { paths } from "./lesson";
import { RubricPicker } from "./Grading";
import { Md } from "./Md";
import { RubricTable } from "./RubricTable";
import { aboutPoints, complete } from "./rubric";
import { Failed } from "./states";
import type { ReviewPage } from "./types";

export function ReviewForm({ page, onSent }: { page: ReviewPage; onSent: () => void }) {
  const def = page.assignment.rubric;
  const max = Number(page.assignment.max_score);
  const [comment, setComment] = useState("");
  const [score, setScore] = useState("");
  const [chosen, setChosen] = useState<Record<string, string>>({});
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [fields, setFields] = useState<Record<string, string>>({});
  const n = Number(score);
  const bad = !comment.trim() || (def ? !complete(def, chosen) : score.trim() !== "" && (!Number.isFinite(n) || n < 0 || (max > 0 && n > max)));
  const send = async (e?: FormEvent) => {
    e?.preventDefault();
    if (bad || busy) return;
    const ok = await confirmDialog({ title: t("Send this review?"), message: t("You cannot change it afterwards."), confirmLabel: t("Send review") });
    if (!ok) return;
    setBusy(true);
    setError(null);
    setFields({});
    try {
      await sendReview(page.review.id, { comment: comment.trim(), ...(def ? { rubric: JSON.stringify(chosen) } : score.trim() ? { score: score.trim() } : {}) });
      toast(t("Review sent"));
      onSent();
    } catch (err) {
      if (err instanceof ApiError && err.fields.length) setFields(Object.fromEntries(err.fields.map((f) => [f.field, f.message])));
      else setError(errorMessage(err));
      setBusy(false);
    }
  };
  return (
    <form className="lms-form stack" onSubmit={(e) => void send(e)}>
      {error && <Alert tone="error">{isolate(error)}</Alert>}
      {def ? (
        <>
          <RubricPicker def={def} chosen={chosen} onChange={setChosen} outOf={max} />
          {fields.rubric && <Alert tone="error">{isolate(fields.rubric)}</Alert>}
          {complete(def, chosen) && <p className="faint">{t("About {points} of {max} points", { points: aboutPoints(def, chosen, max), max })}</p>}
        </>
      ) : (
        <Field label={t("Score out of {max}", { max })} htmlFor="lms-review-score" hint={t("Optional.")} error={fields.score}>
          <input id="lms-review-score" className="input num lms-score-input" inputMode="decimal" value={score} onChange={(e) => setScore(e.target.value)} />
        </Field>
      )}
      <Field label={t("Your review")} htmlFor="lms-review-comment" required hint={t("Say what works and what could be better. Markdown works.")} error={fields.comment}>
        <textarea id="lms-review-comment" className="textarea" rows={7} maxLength={20000} value={comment} onChange={(e) => setComment(e.target.value)} />
      </Field>
      <div className="row">
        <Button type="submit" variant="primary" loading={busy} disabled={bad}>
          {t("Send review")}
        </Button>
      </div>
    </form>
  );
}

/** What a done review says, read-only. */
export function ReviewSent({ page }: { page: ReviewPage }) {
  return (
    <section aria-label={t("Your review")}>
      <h2 className="lms-group">{t("Your review")}</h2>
      <p>
        <Badge tone="green">{t("Sent")}</Badge> {page.review.score !== null && <span>{t("{value} of {value2}", { value: Number(page.review.score), value2: Number(page.assignment.max_score) })}</span>}
      </p>
      {page.review.rubric_result && <RubricTable result={page.review.rubric_result} />}
      {page.review.comment && <Md source={page.review.comment} />}
    </section>
  );
}

export function ReviewView({ id }: { id: string }) {
  const qc = useQueryClient();
  const navigate = useNavigate();
  const q = useQuery({ queryKey: keys.review(id), queryFn: () => getReview(id), staleTime: 0, retry: false });
  useShellTitle(q.data ? q.data.assignment.title : null);
  if (q.error instanceof ApiError && q.error.status === 404) {
    return (
      <EmptyState title={t("This review is not yours or no longer exists")}>
        <Link to={paths.home}>{t("Go to My learning")}</Link>
      </EmptyState>
    );
  }
  if (q.error) return <Failed error={q.error} onRetry={() => void q.refetch()} title={t("Could not load the review")} />;
  const page = q.data;
  if (!page) return <PageLoading label={t("Loading the review")} />;
  const { work, assignment, review } = page;
  const sent = () => {
    void qc.invalidateQueries({ queryKey: keys.reviews });
    void qc.invalidateQueries({ queryKey: keys.review(id) });
    navigate(paths.home);
  };
  return (
    <PageStack className="lms-page">
      <PageHead back={{ to: paths.home, label: t("Back to My learning") }} title={<>{isolate(assignment.title)}</>} description={t("Review a classmate's work")} />
      {assignment.instructions && (
        <details>
          <summary>{t("What was asked")}</summary>
          <Md source={assignment.instructions} />
        </details>
      )}
      <section aria-label={t("The work to review")}>
        <h2 className="lms-group">{t("The work")}</h2>
        <p className="faint">{work.author_name ? isolate(work.author_name) : t("Anonymous")}</p>
        {work.answer ? <Md source={work.answer} /> : <p className="muted">{t("No text, only a file.")}</p>}
        {work.file && (
          <p>
            <a className="btn btn-default btn-md" href={work.file} target="_blank" rel="noopener noreferrer">
              <Glyph name="doc" size={14} /> {t("Open the file")}
            </a>
          </p>
        )}
      </section>
      {review.status === "Done" ? <ReviewSent page={page} /> : <ReviewForm page={page} onSent={sent} />}
    </PageStack>
  );
}

export function ReviewRoute() {
  const { id = "" } = useParams();
  return <ReviewView key={id} id={id} />;
}

/** "Reviews to do" on My learning: the work given to the reader and not yet reviewed. Nothing is drawn when there is none or the list cannot be read. */
export function ReviewsToDo() {
  const q = useQuery({ queryKey: keys.reviews, queryFn: getReviews, staleTime: 60_000, retry: false });
  const todo = (q.data ?? []).filter((r) => r.status === "Assigned");
  if (!todo.length) return null;
  return (
    <section aria-label={t("Reviews to do")}>
      <h2 className="lms-group">{t("Reviews to do")}</h2>
      <ul className="lms-lines">
        {todo.map((r) => (
          <li key={r.id} className="lms-line">
            <div className="lms-line-main">
              <Link to={paths.review(r.id)}>{isolate(r.assignment.title ?? "")}</Link>
              <span className="faint">{isolate(r.course.title ?? "")}</span>
            </div>
          </li>
        ))}
      </ul>
    </section>
  );
}
