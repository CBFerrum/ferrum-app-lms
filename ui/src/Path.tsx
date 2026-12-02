// A learning path: its courses in order, each Completed, In progress, Open or Locked with the reason, and the way to
// join. The server decides every state (what a learner may enrol in is its rule); this draws it.

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Link, useParams } from "react-router";
import { ApiError, errorMessage, t as tr, isolate } from "@ferrum/client";
import { Alert, Badge, Button, EmptyState, PageHead, PageLoading, PageStack, useShellTitle } from "@ferrum/kit";
import { getPath, joinPath, keys } from "./api";
import { paths } from "./lesson";
import { Md } from "./Md";
import { Failed } from "./states";
import type { PathCourse, PathPage } from "./types";

const TONE: Record<PathCourse["state"], "green" | "blue" | "neutral" | "amber"> = { Completed: "green", "In progress": "blue", Open: "neutral", Locked: "amber" };

/** The state as words (never colour alone). */
export function stateLabel(state: PathCourse["state"]): string {
  return state === "Completed" ? tr("Completed") : state === "In progress" ? tr("In progress") : state === "Open" ? tr("Open") : tr("Locked");
}

export function PathView({ id }: { id: string }) {
  const qc = useQueryClient();
  const q = useQuery({ queryKey: keys.path(id), queryFn: () => getPath(id), staleTime: 0, retry: false });
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [skipped, setSkipped] = useState<string[]>([]);
  useShellTitle(q.data ? q.data.path.title : null);
  if (q.error instanceof ApiError && q.error.status === 404) {
    return (
      <EmptyState title={tr("This learning path is not available")}>
        <Link to={paths.catalog}>{tr("Go to the catalog")}</Link>
      </EmptyState>
    );
  }
  if (q.error) return <Failed error={q.error} onRetry={() => void q.refetch()} title={tr("Could not load the learning path")} />;
  const page: PathPage | undefined = q.data;
  if (!page) return <PageLoading label={tr("Loading the learning path")} />;
  const { path, progress, courses } = page;
  const join = async () => {
    setBusy(true);
    setError(null);
    try {
      const r = await joinPath(id);
      setSkipped(r.skipped.map((s) => `${s.course_title}: ${s.reason}`));
      void qc.invalidateQueries({ queryKey: ["lms"] });
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <PageStack className="lms-page">
      <PageHead back={{ to: paths.catalog, label: tr("Back to the catalog") }} title={<>{isolate(path.title)}</>} description={path.summary ? isolate(path.summary) : undefined} />
      {error && <Alert tone="error">{isolate(error)}</Alert>}
      {path.description && <Md source={path.description} />}
      <p>
        {progress ? (
          <Badge tone={progress.status === "Completed" ? "green" : "blue"}>{progress.status === "Completed" ? tr("Path completed") : tr("You are on this path")}</Badge>
        ) : (
          <Button variant="primary" loading={busy} onClick={() => void join()}>
            {tr("Join path")}
          </Button>
        )}
        {path.ordered && <span className="faint"> {tr("Each course opens when the one before it is completed.")}</span>}
      </p>
      {skipped.length > 0 && (
        <Alert tone="warning">
          <p>{tr("You could not be enrolled in:")}</p>
          <ul>
            {skipped.map((s) => (
              <li key={s}>{isolate(s)}</li>
            ))}
          </ul>
        </Alert>
      )}
      <ol className="lms-lines" aria-label={tr("Courses of the path")}>
        {courses.map((c) => (
          <li key={c.course} className="lms-line">
            <div className="lms-line-main">
              {c.slug ? <Link to={paths.course(c.slug)}>{isolate(c.title)}</Link> : <strong>{isolate(c.title)}</strong>}
              {c.reason && <span className="faint">{isolate(c.reason)}</span>}
            </div>
            <Badge tone={TONE[c.state]}>{stateLabel(c.state)}</Badge>
          </li>
        ))}
      </ol>
    </PageStack>
  );
}

export function PathRoute() {
  const { id = "" } = useParams();
  return <PathView key={id} id={id} />;
}
