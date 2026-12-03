// A visitor signs up for a course on its public page (the course answer's `signup`, src/signup.rs `offer`). The
// platform's public guard counts and challenges every sign-up: the page asks for a challenge, solves it in the
// platform's worker (/_shell/v1/guard.js), and posts the answer with the sign-up. A code is mailed; signing in with it
// enrols the person in the course. A challenge is used once: after any answer the next submit asks for a new one.

import { type FormEvent, useEffect, useRef, useState } from "react";
import { ApiError, api, isolate, routeBase, t } from "@ferrum/client";
import { Alert, Button, ButtonLink, Field } from "@ferrum/kit";

declare global {
  interface Window {
    ferrumGuard?: { solve(token: string, bits: number): Promise<string> };
  }
}

/** A token used at once is refused: the platform's own page waits this long after it got the challenge. */
export const GUARD_AGE_MS = 3500;

/** A solved challenge, and when it was handed out. */
interface Challenge {
  token: string;
  nonce: string;
  gotAt: number;
}

let script: Promise<void> | null = null;

/** The platform's solver, loaded once. */
function solver(): Promise<void> {
  if (window.ferrumGuard) return Promise.resolve();
  script ??= new Promise<void>((resolve, reject) => {
    const s = document.createElement("script");
    s.src = "/_shell/v1/guard.js";
    s.onload = () => resolve();
    s.onerror = () => {
      script = null;
      reject(new Error("the guard did not load"));
    };
    document.head.append(s);
  });
  return script;
}

/** Step 1: a challenge for the workspace's sign-up, solved. Nothing when any part fails: the post then goes without
 * `guard` and the server says what to do. */
async function challenge(workspace: string): Promise<Challenge | null> {
  try {
    const r = await fetch(`/api/auth/guard?tenant=${encodeURIComponent(workspace)}&scope=portal.sign_up`);
    if (!r.ok) return null;
    const { token, bits } = (await r.json()) as { token: string; bits: number };
    const gotAt = Date.now();
    await solver();
    const nonce = await window.ferrumGuard!.solve(token, bits);
    return { token, nonce, gotAt };
  } catch {
    return null;
  }
}

export function SignUp({ workspace, signup, course }: { workspace: string; signup: { role: string; passes: Record<string, unknown> }; course: string }) {
  const [name, setName] = useState("");
  const [email, setEmail] = useState("");
  const [website, setWebsite] = useState("");
  const [sending, setSending] = useState(false);
  const [sent, setSent] = useState<string | null>(null);
  const [refusal, setRefusal] = useState<{ words: string; guard: boolean } | null>(null);
  const solved = useRef<Promise<Challenge | null> | null>(null);
  const ask = () => {
    solved.current = challenge(workspace);
  };
  useEffect(() => {
    ask();
  }, [workspace]);

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setSending(true);
    setRefusal(null);
    const pending = solved.current ?? challenge(workspace);
    // A used challenge is never sent twice.
    solved.current = null;
    try {
      const c = await pending;
      if (c && Date.now() - c.gotAt < GUARD_AGE_MS) await new Promise((r) => setTimeout(r, GUARD_AGE_MS - (Date.now() - c.gotAt)));
      await api.post("/api/auth/code/sign-up", {
        tenant: workspace,
        role: signup.role,
        name: name.trim(),
        email: email.trim(),
        passes: signup.passes,
        guard: c ? { token: c.token, nonce: c.nonce, website } : undefined,
      });
      setSent(email.trim());
    } catch (err) {
      const fields = err instanceof ApiError ? err.fields : [];
      const words = fields[0]?.message ?? (err instanceof Error ? err.message : String(err));
      setRefusal({ words, guard: fields.some((f) => f.field === "guard") });
    } finally {
      setSending(false);
    }
  };

  if (sent)
    return (
      <Alert tone="success">
        <strong>{t("Check your mail")}</strong>
        <p>{t("We sent a sign-in code to {email}. Sign in with it and you are enrolled in {course}.", { email: isolate(sent), course: isolate(course) })}</p>
        <ButtonLink href={`${routeBase("lms")}course/${encodeURIComponent(String(signup.passes.course ?? ""))}`} variant="primary">
          {t("Sign in")}
        </ButtonLink>
      </Alert>
    );
  return (
    <form className="lms-signup" onSubmit={(e) => void submit(e)}>
      <h3 className="lms-box-head">{t("Sign up for this course")}</h3>
      <Field label={t("Your name")} required>
        <input className="input" name="name" required maxLength={140} autoComplete="name" value={name} onChange={(e) => setName(e.target.value)} />
      </Field>
      <Field label={t("Your email")} required>
        <input className="input" name="email" type="email" required autoComplete="email" value={email} onChange={(e) => setEmail(e.target.value)} />
      </Field>
      {/* Nobody fills this in: a robot that does is refused by the platform. Off-screen, never display: none. */}
      <input className="sr-only" name="website" tabIndex={-1} aria-hidden="true" autoComplete="off" value={website} onChange={(e) => setWebsite(e.target.value)} />
      {refusal && (
        <p className="field-error" role="alert">
          {refusal.words}
          {refusal.guard && (
            <>
              {" "}
              <Button size="sm" onClick={ask}>
                {t("Try again")}
              </Button>
            </>
          )}
        </p>
      )}
      <div className="lms-box-actions">
        <Button type="submit" variant="primary" loading={sending}>
          {t("Sign up")}
        </Button>
      </div>
    </form>
  );
}
