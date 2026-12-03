// Whole screens drawn to markup from data already in the query cache, without a browser: the
// first paint of the player at each stage of a course, and of the pages around it. They catch a
// screen that cannot draw what the server sends; how it feels is for a person with a browser.

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { renderToStaticMarkup } from "react-dom/server";
import { MemoryRouter, Route, Routes } from "react-router";
import { describe, expect, it } from "vitest";
import { keys } from "./api";
import { AssignmentPanel } from "./Assignment";
import { BuilderRoute, KEY as BUILD, type Data } from "./Builder";
import { Catalog } from "./Catalog";
import { CourseDashboardRoute } from "./CourseDashboard";
import { CourseRoute } from "./Course";
import { Done } from "./Done";
import { DueMarks } from "./Due";
import { LivePanel } from "./Live";
import { previewText } from "./Record";
import { Home } from "./Home";
import { PathRoute } from "./Path";
import { ReviewsToDo, ReviewView } from "./Review";
import { PeerReviewsOfWork } from "./Assignment";
import { SessionWhere } from "./parts";
import { PlayerRoute } from "./Player";
import { PublicCatalog, PublicCertificate, PublicCourse, PublicLesson } from "./Public";
import { docKey, type LessonDoc, LessonEditor } from "./LessonEditor";
import { Intro, Result, Sitting } from "./QuizPlayer";
import { MyGradesRoute, NotEnrolled } from "./Grades";
import { AssignTools, Grading, GroupLine, PeerReviewsPanel } from "./Grading";
import { DiscussionRoute, LessonThreads, OutsideCourse, Reported, ThreadRoute } from "./Discussion";
import { Teaching } from "./Teaching";
import type { PathPage, ReviewPage, ReviewedAttempt, WaitingAttempt, Post, ThreadList, ThreadPage, GradeBook, LiveSession, EnrolmentDue, Attempt, AttemptAnswer, AssignmentState, CoursePage, Dashboard, LessonView, OutlineChapter, QuizState, Roster } from "./types";

const draw = (path: string, route: string, element: React.ReactElement, fill: (qc: QueryClient) => void) => {
  const qc = new QueryClient();
  fill(qc);
  return renderToStaticMarkup(
    <QueryClientProvider client={qc}>
      <MemoryRouter initialEntries={[path]}>
        <Routes>
          <Route path={route} element={element} />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );
};

const chapters = (done: string[] = []): OutlineChapter[] => [
  {
    id: "c1",
    title: "Basics",
    lessons: [
      { id: "l1", title: "Hello Rust", lesson_type: "Article", duration_minutes: 10, is_preview: true, required: true, completed: done.includes("l1") },
      { id: "l2", title: "Ownership on video", lesson_type: "Video", duration_minutes: 25, is_preview: false, required: true, completed: done.includes("l2") },
    ],
  },
  { id: "c2", title: "Practice", lessons: [{ id: "l3", title: "Ownership quiz", lesson_type: "Quiz", duration_minutes: 15, is_preview: false, required: true, quiz: "q1", completed: done.includes("l3") }] },
];

const course = (over: Partial<CoursePage> = {}): CoursePage => ({
  id: "course-1",
  slug: "intro-to-rust",
  title: "Intro to Rust",
  summary: "Ownership first.",
  description: "A **practical** start.",
  cover_image: null,
  level: "Beginner",
  tags: ["rust"],
  category: { id: "g", name: "General" },
  estimated_hours: "2.00",
  lessons: 3,
  total_minutes: 50,
  certificate: true,
  published_at: null,
  visibility: "Internal",
  self_enrollment: true,
  instructors: ["Asha Rao"],
  prerequisites: [],
  cohorts: [],
  chapters: chapters(),
  can_enroll: true,
  enroll_blockers: [],
  is_author: false,
  ...over,
});

const mine = (over = {}) => ({ enrollment: "enr-1", status: "Active" as const, progress_percent: "33.33", completed_lessons: 1, total_lessons: 3, cohort: null, certificate: null, ...over });

const article: LessonView = {
  lesson: { id: "l1", title: "Hello Rust", lesson_type: "Article", content: "# Welcome\n\nLet us begin.", video_embed_url: null, file_url: null, duration_minutes: 10 },
  completed: false,
};

const learnPath = "/learn/intro-to-rust/l1";
const learnRoute = "/learn/:slug/:lesson";

describe("the course player", () => {
  const player = (c: CoursePage, v: LessonView, path = learnPath) => draw(path, learnRoute, <PlayerRoute />, (qc) => (qc.setQueryData(keys.course("intro-to-rust"), c), qc.setQueryData(keys.lesson(v.lesson.id), v)));

  it("offers one step on an unfinished reading: finish it and go on", () => {
    const html = player(course({ my_enrollment: mine(), next_lesson: chapters()[0].lessons[0] }), article);
    expect(html).toContain("Hello Rust");
    expect(html).toContain("Complete and continue");
    expect(html).toContain("Lesson 1 of 3");
    expect(html).toContain("Welcome");
    expect(html).toContain("Course content");
    expect(html).toContain("1 of 3 lessons");
    expect(html).toContain('role="progressbar"');
    expect(html).not.toContain("Previous</a>");
  });

  it("offers Next once the lesson is done, with Previous on a later lesson", () => {
    const view = { ...article, lesson: { ...article.lesson, id: "l2", title: "Ownership on video", lesson_type: "Video" as const, video_embed_url: "https://www.youtube-nocookie.com/embed/abcdefghijk" }, completed: true };
    const html = player(course({ chapters: chapters(["l1", "l2"]), my_enrollment: mine({ progress_percent: "66.67", completed_lessons: 2 }) }), view, "/learn/intro-to-rust/l2");
    expect(html).toContain("Next lesson");
    expect(html).toContain("Previous");
    expect(html).toContain('<iframe src="https://www.youtube-nocookie.com/embed/abcdefghijk"');
    expect(html).toContain("Not playing?");
    expect(html).toContain("Completed");
  });

  it("leaves a quiz to be passed", () => {
    const quiz: QuizState = { id: "q1", title: "Ownership quiz", description: "Read carefully.", passing_percentage: "70.00", time_limit_minutes: 15, questions: 5, max_attempts: 3, attempts_used: 1, attempts_left: 2, best_percentage: "40.00", passed: false, in_progress: null };
    const view: LessonView = { lesson: { id: "l3", title: "Ownership quiz", lesson_type: "Quiz", content: null, video_embed_url: null, file_url: null, duration_minutes: 15 }, completed: false, quiz };
    const html = player(course({ chapters: chapters(["l1", "l2"]), my_enrollment: mine() }), view, "/learn/intro-to-rust/l3");
    expect(html).toContain("Passing the quiz completes this lesson.");
    expect(html).toContain("Start quiz".replace("Start quiz", "Try again"));
    expect(html).toContain("2 of 3 attempts left");
    expect(html).toContain("15 min");
    expect(html).toContain("70%");
    expect(html).not.toContain("Complete and continue");
  });

  it("shows a visitor a free preview, the lock on the rest and the way in", () => {
    const html = player(course({ can_enroll: true }), article);
    expect(html).toContain("free preview");
    expect(html).toContain("Locked. ");
    expect(html).toContain("See the course");
    expect(html).not.toContain("Complete and continue");
  });

  it("tells an instructor nothing counts, and where the builder is", () => {
    const html = player(course({ is_author: true }), article);
    expect(html).toContain("as its instructor");
    expect(html).toContain("/build/course-1?lesson=l1");
  });

  it("asks a learner who left to enrol again", () => {
    const html = player(course({ my_enrollment: mine({ status: "Withdrawn" }) }), article);
    expect(html).toContain("You left this course");
    expect(html).toContain("Enrol again");
  });
});

describe("the end of a course", () => {
  it("says it once, with the certificate in reach", () => {
    const html = renderToStaticMarkup(
      <QueryClientProvider client={new QueryClient()}>
        <MemoryRouter>
          <Done title="Intro to Rust" certificate="cert-1" onClose={() => {}} />
        </MemoryRouter>
      </QueryClientProvider>,
    );
    expect(html).toContain("You completed Intro to Rust");
    expect(html).toContain("View certificate");
    expect(html).toContain("Copy link to check it");
    expect(html).toContain('aria-label="Dismiss"');
  });
});

const attempt = (over: Partial<Attempt> = {}): Attempt => ({
  id: "att-1",
  quiz: "q1",
  quiz_title: "Ownership quiz",
  attempt_no: 2,
  status: "In Progress",
  started_at: "2026-11-01T10:00:00.000Z",
  deadline: "2026-11-01T10:15:00.000Z",
  time_limit_minutes: 15,
  passing_percentage: "70.00",
  max_score: "3.00",
  passed: false,
  seconds_left: 600,
  answers: [
    { question: "a", question_text: "Who **owns** a value?", question_type: "Single Choice", options: [{ key: "k1", text: "One owner" }, { key: "k2", text: "Everyone" }], points: "1.00", response: ["k1"], is_correct: false, points_awarded: null, correct_answer: null, explanation: null },
    { question: "b", question_text: "Pick the borrows", question_type: "Multiple Choice", options: [{ key: "m1", text: "&T" }, { key: "m2", text: "&mut T" }], points: "1.00", response: null, is_correct: false, points_awarded: null, correct_answer: null, explanation: null },
    { question: "c", question_text: "Name the checker", question_type: "Short Answer", options: null, points: "1.00", response: null, is_correct: false, points_awarded: null, correct_answer: null, explanation: null },
  ],
  ...over,
});

const render = (node: React.ReactElement) => renderToStaticMarkup(<QueryClientProvider client={new QueryClient()}>{node}</QueryClientProvider>);

describe("the quiz player", () => {
  it("draws a sitting: timer, question chips, the open question and the way to submit", () => {
    const html = render(<Sitting attempt={attempt()} onFinished={() => {}} onGone={() => {}} />);
    expect(html).toContain('role="timer"');
    expect(html).toContain("10:00");
    expect(html).toContain('aria-label="Question 1, answered"');
    expect(html).toContain('aria-label="Question 2, not answered"');
    expect(html).toContain('aria-current="step"');
    expect(html).toContain("Question 1 of 3");
    expect(html).toContain("<strong>owns</strong>");
    expect(html).toContain('role="radiogroup"');
    expect(html).toContain('type="radio"');
    expect(html).toContain("1 of 3 answered");
    expect(html).toContain("Submit quiz");
    expect(html).toContain("Clear my answer");
    expect(html).toContain("Your answers are saved as you go");
  });

  it("draws_a_widget_for_each_of_the_six_new_types", () => {
    const opts = [{ key: "k1", text: "Sun" }, { key: "k2", text: "Moon" }];
    const mk = (question: string, question_type: AttemptAnswer["question_type"], over: Partial<AttemptAnswer> = {}): AttemptAnswer => ({ question, question_text: `Q ${question}`, question_type, options: null, points: "1.00", response: null, is_correct: false, points_awarded: null, correct_answer: null, explanation: null, ...over });
    const kinds: [AttemptAnswer, string][] = [
      [mk("n", "Numeric"), 'inputMode="decimal"'],
      [mk("o", "Ordering", { options: opts }), "Move up"],
      [mk("m", "Matching", { options: opts, choices: [{ key: "c1", text: "Star" }] }), "<select"],
      [mk("b", "Fill in the Blanks", { blanks: 2 }), "Blank 2"],
      [mk("e", "Essay"), 'maxLength="50000"'],
      [mk("f", "File Upload"), 'type="file"'],
    ];
    for (const [q, expected] of kinds) {
      const html = render(<Sitting attempt={attempt({ answers: [q] })} onFinished={() => {}} onGone={() => {}} />);
      expect(html.toLowerCase(), q.question_type).toContain(expected.toLowerCase());
    }
  });

  it("a_result_that_waits_for_a_grader_says_so", () => {
    const quiz: QuizState = { id: "q1", title: "Q", description: null, passing_percentage: "70", time_limit_minutes: 0, questions: 1, max_attempts: 0, attempts_used: 1, attempts_left: null, best_percentage: null, passed: false, in_progress: null };
    const waiting = attempt({ status: "Awaiting Grading", score: "0", percentage: "0", answers: [{ ...attempt().answers[0], question_type: "Essay", options: null, by_person: true, response: "My essay" }] });
    const html = render(<Result attempt={waiting} late={false} quiz={quiz} starting={false} onAgain={() => {}} onBack={() => {}} />);
    expect(html).toContain("not final");
    expect(html).toContain("Waiting for a grade");
    expect(html).not.toContain("Not passed this time");
    expect(html).not.toContain("Try again");
    expect(html).not.toContain("Not correct");
  });

  it("the_review_shows_a_numeric_and_a_matching_key", () => {
    const quiz: QuizState = { id: "q1", title: "Q", description: null, passing_percentage: "70", time_limit_minutes: 0, questions: 2, max_attempts: 0, attempts_used: 1, attempts_left: null, best_percentage: null, passed: false, in_progress: null };
    const base = attempt().answers[0];
    const done = attempt({
      status: "Submitted",
      score: "0",
      percentage: "0",
      answers: [
        { ...base, question: "n", question_type: "Numeric", options: null, response: "9", correct_answer: { answer: "3.5", tolerance: "0.1" } },
        { ...base, question: "m", question_type: "Matching", options: [{ key: "k1", text: "Sun" }], choices: [{ key: "c1", text: "Star" }, { key: "c2", text: "Moon" }], response: { k1: "c2" }, correct_answer: [{ item: "Sun", matches: "Star" }] },
      ],
    });
    const html = render(<Result attempt={done} late={false} quiz={quiz} starting={false} onAgain={() => {}} onBack={() => {}} />);
    expect(html).not.toContain("[object Object]");
    expect(html).toContain("3.5 (± 0.1)");
    expect(html).toContain("Sun → Star");
    expect(html).toContain("Sun → Moon");
  });

  it("draws a sitting with no time limit without a clock", () => {
    const html = render(<Sitting attempt={attempt({ time_limit_minutes: 0, deadline: null, seconds_left: null })} onFinished={() => {}} onGone={() => {}} />);
    expect(html).not.toContain('role="timer"');
  });

  it("draws the result with what was right, what was wrong and the answers the quiz showed", () => {
    const done = attempt({
      status: "Submitted",
      score: "1.00",
      percentage: "33.33",
      passed: false,
      answers: attempt().answers.map((a, i) => ({ ...a, is_correct: i === 0, points_awarded: i === 0 ? "1.00" : "0.00", correct_answer: i === 0 ? ["One owner"] : ["&T", "&mut T"], explanation: i === 1 ? "Both are borrows." : null })),
    });
    const quiz: QuizState = { id: "q1", title: "Ownership quiz", description: null, passing_percentage: "70.00", time_limit_minutes: 15, questions: 3, max_attempts: 3, attempts_used: 2, attempts_left: 1, best_percentage: "33.33", passed: false, in_progress: null };
    const html = render(<Result attempt={done} late={false} quiz={quiz} starting={false} onAgain={() => {}} onBack={() => {}} />);
    expect(html).toContain("Not passed this time");
    expect(html).toContain("33.3%");
    expect(html).toContain("1 of 3 questions right");
    expect(html).toContain("Correct answer:");
    expect(html).toContain("&amp;mut T");
    expect(html).toContain("Both are borrows.");
    expect(html).toContain("Try again");
    expect(html).toContain("(1 left)");
  });

  it("says when time ran out", () => {
    const quiz: QuizState = { id: "q1", title: "Q", description: null, passing_percentage: "70", time_limit_minutes: 15, questions: 3, max_attempts: 0, attempts_used: 1, attempts_left: null, best_percentage: null, passed: false, in_progress: null };
    const html = render(<Result attempt={attempt({ status: "Timed Out", score: "0", percentage: "0" })} late quiz={quiz} starting={false} onAgain={() => {}} onBack={() => {}} />);
    expect(html).toContain("Time ran out");
  });

  it("lets a learner resume an attempt under way, by choice", () => {
    const quiz: QuizState = { id: "q1", title: "Q", description: null, passing_percentage: "70", time_limit_minutes: 15, questions: 3, max_attempts: 1, attempts_used: 1, attempts_left: 0, best_percentage: null, passed: false, in_progress: { attempt: "att-1", deadline: "2026-11-01T10:15:00.000Z" } };
    const html = render(<Intro quiz={quiz} starting={false} error={null} onStart={() => {}} onReview={() => {}} />);
    expect(html).toContain("You have an attempt under way");
    expect(html).toContain("Resume quiz");
    expect(html).not.toContain("disabled");
  });

  it("closes the door when the attempts are used up", () => {
    const quiz: QuizState = { id: "q1", title: "Q", description: null, passing_percentage: "70", time_limit_minutes: 0, questions: 3, max_attempts: 2, attempts_used: 2, attempts_left: 0, best_percentage: "50", passed: false, in_progress: null };
    const html = render(<Intro quiz={quiz} starting={false} error={null} onStart={() => {}} onReview={() => {}} />);
    expect(html).toContain("All 2 attempts used");
    expect(html).toContain("disabled");
  });
});

describe("assignments", () => {
  const state = (over: Partial<AssignmentState> = {}): AssignmentState => ({
    id: "as1",
    title: "Write a parser",
    instructions: "Parse **this**.",
    submission_type: "Text or File",
    max_score: "100.00",
    passing_score: "60.00",
    due_date: "2030-01-01",
    overdue: false,
    accept_late: true,
    allow_resubmission: true,
    max_submissions: 0,
    passed: false,
    can_submit: true,
    reason: null,
    submissions: [],
    ...over,
  });

  it("asks for work not yet handed in", () => {
    const html = render(<AssignmentPanel state={state()} lessonId="l9" onProgress={() => {}} />);
    expect(html).toContain("Write a parser");
    expect(html).toContain("<strong>this</strong>");
    expect(html).toContain("Your answer");
    expect(html).toContain("Choose a file");
    expect(html).toContain("Hand in");
  });

  it("shows a grade and the feedback, and takes a new version when changes were asked for", () => {
    const html = render(
      <AssignmentPanel
        state={state({ submissions: [{ id: "s1", number: "SUB-1", submission_no: 1, status: "Needs Revision", score: null, passed: false, submitted_at: "2026-11-01T10:00:00.000Z", late: false, feedback: "Add *tests*." }] })}
        lessonId="l9"
        onProgress={() => {}}
      />,
    );
    expect(html).toContain("Your instructor asked for changes.");
    expect(html).toContain("Add <em>tests</em>.");
    expect(html).toContain("Hand in");
  });

  it("lets work waiting for a grade be changed", () => {
    const html = render(
      <AssignmentPanel state={state({ can_submit: false, reason: "your submission is waiting to be graded: edit it instead", submissions: [{ id: "s1", number: null, submission_no: 1, status: "Submitted", score: null, passed: false, submitted_at: "2026-11-01T10:00:00.000Z", late: true, feedback: null }] })} lessonId="l9" onProgress={() => {}} />,
    );
    expect(html).toContain("(late)");
    expect(html).toContain("Change my work");
    expect(html).not.toContain("waiting to be graded: edit it instead");
  });

  it("gives the server's reason when nothing more can be handed in", () => {
    const html = render(<AssignmentPanel state={state({ can_submit: false, reason: "the deadline (2026-01-01) has passed", overdue: true })} lessonId="l9" onProgress={() => {}} />);
    expect(html).toContain("The deadline (2026-01-01) has passed.");
    expect(html).not.toContain("Hand in</button>");
  });
});

describe("my learning", () => {
  const dash: Dashboard = {
    courses: [
      { enrollment: "e1", course: { id: "course-1", slug: "intro-to-rust", title: "Intro to Rust", cover_image: null }, status: "Active", progress_percent: "33.33", completed_lessons: 1, total_lessons: 3, enrolled_on: "2026-10-01", last_activity_at: "2026-10-30T10:00:00.000Z", completed_at: null, next_lesson: chapters()[0].lessons[1], cohort: { id: "co", title: "Autumn" }, certificate: null },
      { enrollment: "e2", course: { id: "course-2", slug: "safety", title: "Site safety", cover_image: null }, status: "Completed", progress_percent: "100", completed_lessons: 4, total_lessons: 4, enrolled_on: "2026-09-01", last_activity_at: null, completed_at: "2026-09-20T10:00:00.000Z", next_lesson: null, cohort: null, certificate: { id: "cert-1", number: "CERT-2026-000001", verification_code: "ABCD-EFGH" } },
    ],
    due_assignments: [{ assignment: "as1", title: "Write a parser", course: { id: "course-1", title: "Intro to Rust" }, lesson: "l9", due_date: "2020-01-01", status: "Not Submitted", overdue: true }],
    upcoming_sessions: [{ session: "s1", title: "Office hour", starts_at: "2030-01-01T10:00:00.000Z", local_start: "2030-01-01T11:00:00+01:00", time_zone: "Europe/Berlin", duration_minutes: 60, join_url: "https://meet.example/x", cohort: "co", cohort_title: "Autumn", course_title: "Intro to Rust" }],
    certificates: [{ id: "cert-1", number: "CERT-2026-000001", course_title: "Site safety", verification_code: "ABCD-EFGH" }],
    learning_paths: [{ id: "p1", title: "Systems track", courses: 3, completed: 1, progress_percent: "33.33" }],
  };

  it("leads with where to go on, then everything else", () => {
    const html = draw("/", "/", <Home />, (qc) => qc.setQueryData(keys.dashboard, dash));
    expect(html).toContain("Pick up where you left off");
    expect(html).toContain("Up next: <strong>Ownership on video</strong>");
    expect(html).toContain("Continue");
    expect(html).toContain('href="/learn/intro-to-rust/l2"');
    expect(html).toContain("Completed");
    expect(html).toContain("Write a parser");
    expect(html).toContain("Not handed in");
    expect(html).toContain("days late");
    expect(html).toContain("Office hour");
    expect(html).toContain('href="https://meet.example/x"');
    expect(html).toContain("Systems track");
    expect(html).toContain("CERT-2026-000001");
    expect(html).toContain("2 courses · 1 completed");
  });

  it("welcomes someone who has not started", () => {
    const html = draw("/", "/", <Home />, (qc) => qc.setQueryData(keys.dashboard, { courses: [], due_assignments: [], upcoming_sessions: [], certificates: [], learning_paths: [] } satisfies Dashboard));
    expect(html).toContain("You have not started a course yet");
    expect(html).toContain('href="/catalog"');
  });

  it("shows the Teaching tab to an instructor", () => {
    const html = draw("/", "/", <Home />, (qc) => (qc.setQueryData(keys.dashboard, dash), qc.setQueryData(["me"], { user: { id: "u", email: "i@x.test", full_name: "I", is_admin: false, roles: ["Instructor"] } })));
    expect(html).toContain('href="/teaching"');
    expect(draw("/", "/", <Home />, (qc) => qc.setQueryData(keys.dashboard, dash))).not.toContain('href="/teaching"');
  });
});

describe("the catalog and a course", () => {
  it("lists courses with the viewer's own standing and the learning paths", () => {
    const card = { ...course(), lessons: 3, my_enrollment: { id: "e", status: "Active", progress_percent: "40.00" } };
    const html = draw("/catalog", "/catalog", <Catalog />, (qc) => qc.setQueryData(keys.catalog({ q: "", category: "", level: "", tag: "" }), { pages: [{ courses: [card], next_cursor: "more", learning_paths: [{ id: "p1", title: "Systems track", summary: null, courses: 3 }] }], pageParams: [""] }));
    expect(html).toContain("1 course and more");
    expect(html).toContain("Intro to Rust");
    expect(html).toContain('aria-valuenow="40"');
    expect(html).toContain("Systems track");
    expect(html).toContain("Show more courses");
    expect(html).toContain('type="search"');
  });

  it("says the reasons when enrolling is not possible", () => {
    const html = draw("/course/intro-to-rust", "/course/:ref", <CourseRoute />, (qc) => qc.setQueryData(keys.course("intro-to-rust"), course({ can_enroll: false, enroll_blockers: ["complete these courses first: Basics"], prerequisites: [{ id: "p", slug: "basics", title: "Basics" }] })));
    expect(html).toContain("You cannot enrol yet");
    expect(html).toContain("Complete these courses first: Basics");
    expect(html).toContain('href="/course/basics"');
  });

  it("offers cohorts with their places when enrolling is possible", () => {
    const html = draw("/course/intro-to-rust", "/course/:ref", <CourseRoute />, (qc) =>
      qc.setQueryData(keys.course("intro-to-rust"), course({ cohorts: [{ id: "co1", title: "Autumn", start_date: "2026-11-02", end_date: "2026-12-20", places: { capacity: 20, taken: 20, free: 0 } }, { id: "co2", title: "Spring", start_date: "2027-03-01", end_date: "2027-05-01", places: { capacity: 0, taken: 4, free: null } }] })),
    );
    expect(html).toContain("Take this course");
    expect(html).toContain("On my own");
    expect(html).toContain("Full");
    expect(html).toContain("No limit on places");
    expect(html).toContain("Enrol");
  });

  it("continues an enrolled course and shows the instructor's tools", () => {
    const html = draw("/course/intro-to-rust", "/course/:ref", <CourseRoute />, (qc) => qc.setQueryData(keys.course("intro-to-rust"), course({ is_author: true, my_enrollment: mine(), can_enroll: false })));
    expect(html).toContain("Your progress");
    expect(html).toContain("Continue");
    expect(html).toContain("You teach this course");
    expect(html).toContain("Open the builder");
  });

  it("shows the certificate of a finished course", () => {
    const html = draw("/course/intro-to-rust", "/course/:ref", <CourseRoute />, (qc) => qc.setQueryData(keys.course("intro-to-rust"), course({ chapters: chapters(["l1", "l2", "l3"]), my_enrollment: mine({ status: "Completed", progress_percent: "100", certificate: "cert-1" }), can_enroll: false })));
    expect(html).toContain("You completed this course");
    expect(html).toContain("View certificate");
  });
});

describe("teaching", () => {
  it("lists the courses with what is waiting", () => {
    const html = draw("/teaching", "/teaching", <Teaching />, (qc) =>
      qc.setQueryData(keys.teaching, [{ id: "course-1", slug: "intro-to-rust", title: "Intro to Rust", status: "Published", enrolled: 20, active: 12, completed: 8, completion_rate: "40.00", average_progress: "55.50", submissions_to_grade: 3 }]),
    );
    expect(html).toContain("1 course");
    expect(html).toContain("3 to grade");
    expect(html).toContain('href="/teaching/course-1"');
    expect(html).toContain('href="/build/course-1"');
  });

  it("invites an instructor with no courses to start one", () => {
    const html = draw("/teaching", "/teaching", <Teaching />, (qc) => qc.setQueryData(keys.teaching, []));
    expect(html).toContain("You do not teach a course yet");
  });

  const roster: Roster = {
    course: { id: "course-1", slug: "intro-to-rust", title: "Intro to Rust" },
    enrolled: 2,
    completed: 1,
    completion_rate: "50.00",
    learners: [
      { enrollment: "e1", number: "ENR-1", learner: "asha@school.test", learner_name: "Asha Rao", status: "Active", progress_percent: "40.00", completed_lessons: 2, total_lessons: 5, enrolled_on: "2026-10-01", last_activity_at: "2026-10-02T10:00:00.000Z", completed_at: null, cohort: null, certificate: null, quizzes_passed: 1, best_quiz_percentage: "80.00", submissions_to_grade: 2 },
      { enrollment: "e2", number: "ENR-2", learner: "bo@school.test", learner_name: null, status: "Completed", progress_percent: "100.00", completed_lessons: 5, total_lessons: 5, enrolled_on: "2026-10-01", last_activity_at: "2026-11-01T10:00:00.000Z", completed_at: "2026-11-01T10:00:00.000Z", cohort: null, certificate: "CERT-1", quizzes_passed: 2, best_quiz_percentage: "95.00", submissions_to_grade: 0 },
    ],
  };

  it("shows a class: the numbers, the bands and each learner", () => {
    const html = draw("/teaching/course-1", "/teaching/:course", <CourseDashboardRoute />, (qc) => qc.setQueryData(keys.roster("course-1"), roster));
    expect(html).toContain("Intro to Rust");
    expect(html).toContain("Where the class is");
    expect(html).toContain("Asha Rao");
    expect(html).toContain("bo@school.test");
    expect(html).toContain("2 to grade");
    expect(html).toContain("Finished");
    expect(html).toContain("Add learners");
    expect(html).toContain('aria-expanded="false"');
  });

  it("the_dashboard_offers_announce", () => {
    const html = draw("/teaching/course-1", "/teaching/:course", <CourseDashboardRoute />, (qc) => qc.setQueryData(keys.roster("course-1"), roster));
    expect(html).toContain("Announce");
  });

  it("starts the builder from the data of a course", () => {
    const data: Data = {
      course: { id: "course-1", version: 3, title: "Intro to Rust", slug: "intro-to-rust", status: "Draft" },
      chapters: [{ id: "c1", title: "Basics", position: 1, version: 1 }, { id: "c2", title: "Practice", position: 2, version: 1 }],
      lessons: [
        { id: "l1", title: "Hello Rust", chapter: "c1", position: 1, version: 1, lesson_type: "Article", duration_minutes: 10, is_preview: true, required: true, quiz: null, assignment: null },
        { id: "l3", title: "Ownership quiz", chapter: "c2", position: 1, version: 1, lesson_type: "Quiz", duration_minutes: 15, is_preview: false, required: true, quiz: "q1", assignment: null },
      ],
      quizzes: { q1: 0 },
    };
    const html = draw("/build/course-1", "/build/:course", <BuilderRoute />, (qc) => qc.setQueryData(BUILD("course-1"), data));
    expect(html).toContain("Basics");
    expect(html).toContain("Move Hello Rust down");
    expect(html).toContain("Move Ownership quiz up");
    expect(html).toContain("Move Basics down");
    expect(html).toContain("Publish (1 to fix)");
    expect(html).toContain('aria-pressed="true"');
    expect(html).toContain("Choose a lesson to write");
    expect(html).toContain('draggable="true"');
  });
});

describe("pages for anyone", () => {
  const pub = (path: string, route: string, element: React.ReactElement, fill: (qc: QueryClient) => void) => draw(path, route, element, fill);

  it("shows the public catalog with a way to check a certificate", () => {
    const html = pub("/c/acme", "/c/:workspace", <PublicCatalog />, (qc) => {
      qc.setQueryData(["lms", "public", "acme", { q: "", category: "", level: "", tag: "" }], { pages: [{ courses: [{ ...course(), my_enrollment: undefined }], next_cursor: null }], pageParams: [""] });
      qc.setQueryData(["lms", "public", "acme", "categories"], [{ id: "g", name: "General", courses: 1 }]);
    });
    expect(html).toContain("Check a certificate");
    expect(html).toContain('href="/c/acme/intro-to-rust"');
    expect(html).toContain("General (1)");
  });

  it("shows a course page with its free previews and a way to sign in", () => {
    const html = pub("/c/acme/intro-to-rust", "/c/:workspace/:slug", <PublicCourse />, (qc) => qc.setQueryData(["lms", "public", "acme", "course", "intro-to-rust"], course({ chapters: chapters() })));
    expect(html).toContain("Sign in to enrol");
    expect(html).toContain('href="/lms/course/intro-to-rust"');
    expect(html).toContain('href="/c/acme/intro-to-rust/lessons/l1"');
    expect(html).toContain("Locked. ");
  });

  it("the_course_page_offers_sign_up_only_when_the_course_takes_it", () => {
    const page = (over: Partial<CoursePage>) => pub("/c/acme/intro-to-rust", "/c/:workspace/:slug", <PublicCourse />, (qc) => qc.setQueryData(["lms", "public", "acme", "course", "intro-to-rust"], course(over)));
    const signup = { role: "Online Learner", passes: { course: "intro-to-rust" } };
    expect(page({ signup: null })).not.toContain("Sign up for this course");
    expect(page({ signup, self_enrollment: false })).not.toContain("Sign up for this course");
    const html = page({ signup });
    expect(html).toContain("Sign up for this course");
    expect(html).toContain('name="website"');
    expect(html).toContain("Sign in to enrol");
  });

  it("shows a free-preview lesson", () => {
    const html = pub("/c/acme/intro-to-rust/lessons/l1", "/c/:workspace/:slug/lessons/:lesson", <PublicLesson />, (qc) => {
      qc.setQueryData(["lms", "public", "acme", "course", "intro-to-rust"], course());
      qc.setQueryData(["lms", "public", "acme", "lesson", "l1"], article.lesson);
    });
    expect(html).toContain("Hello Rust");
    expect(html).toContain("Free preview");
    expect(html).toContain("Sign in to enrol");
  });

  it("says a certificate is valid, or that it was revoked", () => {
    const cert = (valid: boolean) => ({ valid, status: valid ? "Valid" : "Revoked", number: "CERT-2026-000001", learner_name: "Asha Rao", course_title: "Intro to Rust", issued_on: "2026-11-01", issuer: "Acme", verification_code: "ABCD-EFGH" });
    const draws = (valid: boolean) => pub("/c/acme/certificate/ABCD-EFGH", "/c/:workspace/certificate/:code", <PublicCertificate />, (qc) => qc.setQueryData(["lms", "public", "acme", "certificate", "ABCD-EFGH"], cert(valid)));
    expect(draws(true)).toContain("This certificate is valid");
    expect(draws(true)).toContain("Asha Rao");
    expect(draws(false)).toContain("This certificate was revoked");
    expect(draws(true)).toContain("/api/site/acme/lms/certificates/ABCD-EFGH/view");
  });

  it("says expired or replaced, with the date, instead of revoked", () => {
    const cert = (status: string) => ({ valid: false, status, expires_on: "2026-06-30", number: "CERT-1", learner_name: "Asha Rao", course_title: "Site safety", issued_on: "2025-06-30", issuer: null, verification_code: "ABCD-EFGH" });
    const draws = (status: string) => pub("/c/acme/certificate/ABCD-EFGH", "/c/:workspace/certificate/:code", <PublicCertificate />, (qc) => qc.setQueryData(["lms", "public", "acme", "certificate", "ABCD-EFGH"], cert(status)));
    expect(draws("Expired")).toContain("This certificate has expired");
    expect(draws("Expired")).toContain("<dt>Expired</dt>");
    expect(draws("Superseded")).toContain("replaced by a newer one");
    expect(draws("Superseded")).not.toContain("was revoked");
  });
});

describe("the lesson editor", () => {
  const lesson = (over: Partial<LessonDoc> = {}): LessonDoc => ({
    id: "l3", version: 1, title: "Ownership quiz", chapter: "c2", position: 1, lesson_type: "Quiz", duration_minutes: 15, is_preview: false, required: true,
    content: null, video_url: null, video_embed_url: null, video_file: null, captions_file: null, video_seconds: null, watch_percent: null, attachment: null, quiz: null, assignment: null, package_file: null, package_standard: null,
    package_launch: null, package_activity: null, lti_tool: null, lti_target_url: null, lti_custom: null, ...over,
  });
  const editor = (doc: LessonDoc) =>
    draw("/build/course-1", "/build/:course", <LessonEditor id={doc.id} course="course-1" slug="intro-to-rust" onChanged={() => {}} onDeleted={() => {}} />, (qc) => qc.setQueryData(docKey(doc.id), doc));

  it("makes a new quiz where the lesson is, instead of leaving for a blank form that loses the lesson's kind", () => {
    const html = editor(lesson());
    expect(html).toContain("New quiz");
    expect(html).not.toContain("/e/LmsQuiz/new");
  });

  it("the_editor_offers_upload_captions_length_and_share_for_a_video_lesson", () => {
    const bare = editor(lesson({ lesson_type: "Video" }));
    expect(bare).toContain("Or upload a video");
    expect(bare).toContain('accept="video/*"');
    expect(bare).not.toContain("Watched to complete");
    const withFile = editor(lesson({ lesson_type: "Video", video_file: "/files/f1", video_seconds: 120 }));
    expect(withFile).toContain("Captions");
    expect(withFile).toContain("Video length (seconds)");
    expect(withFile).toContain("Watched to complete (%)");
    expect(withFile).toContain("Remove the video");
  });

  it("opens the lesson's quiz once it has one", () => {
    const html = editor(lesson({ quiz: "q1" }));
    expect(html).toContain('href="/e/LmsQuiz/q1"');
    expect(html).not.toContain("New quiz");
  });
});

describe("live sessions on a lesson", () => {
  const at = (minutes: number) => new Date(Date.UTC(2030, 0, 1, 10, 0) + minutes * 60_000).toISOString();
  const session = (over: Partial<LiveSession> = {}): LiveSession => ({ session: "s1", cohort: "co", title: "Office hour", starts_at: at(0), duration_minutes: 60, join_url: "https://meet.example/x", has_meeting: true, attended: null, minutes: null, ...over });
  const panel = (s: LiveSession, now: number, learning = true) => render(<MemoryRouter><LivePanel sessions={[s]} learning={learning} now={now} /></MemoryRouter>);
  const t0 = Date.parse(at(0));

  it("holds the way in back until the session opens, then offers the learner's own link", () => {
    const early = panel(session(), t0 - 60 * 60_000);
    expect(early).toContain("Not open yet");
    expect(early).not.toContain("https://meet.example/x");
    const now = panel(session(), t0 + 5 * 60_000);
    expect(now).toContain("Live now");
    expect(now).toContain('href="https://meet.example/x"');
  });

  it("says after the end whether the learner was credited, and why not", () => {
    const over = t0 + 2 * 60 * 60_000;
    expect(panel(session({ attended: true, minutes: 55 }), over)).toContain("This lesson is credited");
    const short = panel(session({ attended: false, minutes: 12 }), over);
    expect(short).toContain("Not credited");
    expect(short).toContain("12 of 60 min");
    expect(panel(session(), over)).toContain("read from the meeting");
    expect(panel(session(), over)).not.toContain("https://meet.example/x");
  });

  it("sends an author to the cohort for its attendance", () => {
    const html = panel(session(), t0 - 60 * 60_000, false);
    expect(html).toContain('href="/e/LmsCohort/co"');
    expect(html).not.toContain("Not credited");
  });

  it("says when no cohort session names the lesson", () => {
    expect(render(<LivePanel sessions={[]} learning />)).toContain("No live session is set for this lesson in your cohort yet.");
  });
});

describe("due dates and recertification", () => {
  const dues = (d: Partial<EnrolmentDue>) => new Map([["e1", { id: "e1", due_date: null, cycle: 1, ...d }]]);
  it("marks an overdue enrolment and a renewal", () => {
    const html = render(<DueMarks enrollment="e1" dues={dues({ due_date: "2026-11-01", cycle: 2 })} today="2026-11-05" />);
    expect(html).toContain("Overdue");
    expect(html).toContain("4 days late");
    expect(html).toContain("Recertification");
  });
  it("says when it is due, and says nothing for a plain enrolment", () => {
    expect(render(<DueMarks enrollment="e1" dues={dues({ due_date: "2026-11-07" })} today="2026-11-05" />)).toContain("Due in 2 days");
    expect(render(<DueMarks enrollment="e1" dues={dues({ due_date: "2026-11-07" })} today="2026-11-05" />)).not.toContain("Overdue");
    expect(render(<DueMarks enrollment="e1" dues={dues({})} today="2026-11-05" />)).toBe("");
    expect(render(<DueMarks enrollment="other" dues={dues({ due_date: "2020-01-01" })} />)).toBe("");
  });
});

describe("an enrolment rule's preview", () => {
  it("says how many people it would enrol", () => {
    const p = { matching: 5, would_enrol: 3, enrolments: 3, open_courses: 1, already_enrolled: 2, switched_on: false };
    expect(previewText(p)).toBe("3 people would be enrolled at the next upkeep.");
    expect(previewText({ ...p, would_enrol: 1 })).toBe("1 person would be enrolled at the next upkeep.");
  });
});

describe("the gradebook", () => {
  const book = (over: Partial<GradeBook> = {}): GradeBook => ({
    course: { id: "course-1", title: "Intro to Rust", slug: "intro-to-rust", min_grade_percent: "60.00" },
    categories: [{ category: "Quizzes", weight: "100", drop_lowest: 0 }],
    items: [
      { id: "i1", title: "Ownership quiz", category: "Quizzes", source: "Quiz", max_points: "10.00", released: true },
      { id: "i2", title: "Final project", category: "Quizzes", source: "Assignment", max_points: "50.00", released: false },
    ],
    learners: [
      { enrollment: "e1", learner: "asha@school.test", learner_name: "Asha Rao", marks: [{ item: "i1", points: "8.00", excused: false, late_days: 2, late_penalty_percent: "10", overridden: true, comment: "Well done" }, { item: "i2", points: null, excused: true, late_days: 0, late_penalty_percent: "0", overridden: false, comment: null }], total_percent: "80.00", grade: "B" },
      { enrollment: "e2", learner: "bo@school.test", learner_name: null, marks: [], total_percent: null, grade: null },
    ],
    ...over,
  });
  const teacher = (b: GradeBook) => draw("/teaching/course-1?tab=gradebook", "/teaching/:course", <CourseDashboardRoute />, (qc) => (qc.setQueryData(keys.roster("course-1"), { course: { id: "course-1", slug: "intro-to-rust", title: "Intro to Rust" }, enrolled: 0, completed: 0, completion_rate: "0", learners: [] }), qc.setQueryData(keys.gradebook("course-1"), b)));

  it("an_instructor_sees_every_learner_and_item_with_totals", () => {
    const html = teacher(book());
    expect(html).toContain("Asha Rao");
    expect(html).toContain("bo@school.test");
    expect(html).toContain("Ownership quiz");
    expect(html).toContain("Final project");
    expect(html).toContain("Excused");
    expect(html).toContain("80%");
    expect(html).toContain(">B<");
    expect(html).toContain("−10%");
    expect(html).toContain("Download CSV");
  });

  it("an_item_not_released_says_so", () => {
    expect(teacher(book())).toContain("Not released");
  });

  it("a_course_without_grade_items_offers_to_add_one", () => {
    const html = teacher(book({ items: [], learners: [] }));
    expect(html).toContain("Add a grade item");
    expect(html).toContain("/e/LmsGradeItem/new");
  });

  it("a_learner_reads_their_own_marks_and_the_total", () => {
    const b = book();
    const html = draw("/course/intro-to-rust/grades", "/course/:slug/grades", <MyGradesRoute />, (qc) => qc.setQueryData(keys.grades("intro-to-rust"), { ...b, learners: [b.learners[0]] }));
    expect(html).toContain("8 of 10");
    expect(html).toContain("Late: −10%");
    expect(html).toContain("Well done");
    expect(html).toContain("80%");
    expect(html).toContain("The course asks for a total of 60%.");
    expect(html).not.toContain("Final project");
  });

  it("a_learner_not_enrolled_is_told_so", () => {
    const html = draw("/x", "/x", <NotEnrolled slug="intro-to-rust" />, () => {});
    expect(html).toContain("You are not enrolled in this course");
    expect(html).toContain('href="/course/intro-to-rust"');
  });
});

describe("discussions", () => {
  const post = (over: Partial<Post> = {}): Post => ({ id: "p1", title: "How do borrows work?", body: "I am stuck.", author_name: "Asha Rao", by_instructor: false, answer: false, pinned: false, closed: false, removed: false, replies: 2, last_post_at: "2026-11-02T10:00:00.000Z", created_at: "2026-11-01T10:00:00.000Z", lesson: null, mine: false, ...over });
  const page = (over: Partial<ThreadPage> = {}): ThreadPage => ({ thread: post(), replies: [post({ id: "r1", title: null, body: "Read chapter 4.", author_name: "Tara", by_instructor: true, answer: true })], following: false, moderator: false, ...over });
  const thread = (p: ThreadPage) => draw("/course/intro-to-rust/discussion/p1", "/course/:slug/discussion/:thread", <ThreadRoute />, (qc) => (qc.setQueryData(keys.thread("p1"), p), qc.setQueryData(keys.course("intro-to-rust"), course())));
  const list = (l: ThreadList) => draw("/course/intro-to-rust/discussion", "/course/:slug/discussion", <DiscussionRoute />, (qc) => (qc.setQueryData(keys.threads("intro-to-rust"), l), qc.setQueryData(keys.course("intro-to-rust"), course())));

  it("the_list_puts_pinned_threads_first_as_the_server_sent_them", () => {
    const html = list({ moderator: false, threads: [post({ id: "a", title: "Pinned one", pinned: true }), post({ id: "b", title: "Plain one" })] });
    expect(html.indexOf("Pinned one")).toBeGreaterThan(-1);
    expect(html.indexOf("Pinned one")).toBeLessThan(html.indexOf("Plain one"));
    expect(html).toContain("Pinned");
    expect(html).toContain("New thread");
  });

  it("a_thread_shows_the_answer_and_takes_replies", () => {
    const html = thread(page());
    expect(html).toContain("Instructor&#x27;s answer");
    expect(html).toContain("Read chapter 4.");
    expect(html).toContain("Your reply");
    expect(html).toContain("Follow");
  });

  it("a_closed_thread_offers_no_reply_box", () => {
    const html = thread(page({ thread: post({ closed: true }) }));
    expect(html).not.toContain("Your reply");
    expect(html).toContain("takes no more replies");
  });

  it("a_learner_reads_a_removed_post_as_removed", () => {
    const html = thread(page({ replies: [post({ id: "r2", removed: true, body: null, author_name: null, title: null })] }));
    expect(html).toContain("This post was removed");
  });

  it("an_instructor_reads_it_with_who_removed_it_and_why", () => {
    const html = thread(page({ moderator: true, replies: [post({ id: "r2", removed: true, body: "Rude words", removed_by: "tara@school.test", removed_reason: "Rude" })] }));
    expect(html).toContain("Rude words");
    expect(html).toContain("Removed by tara@school.test: Rude");
  });

  it("moderation_is_offered_to_moderators_only", () => {
    expect(thread(page())).not.toContain("Mark as answer");
    expect(thread(page())).not.toContain(">Pin<");
    const html = thread(page({ moderator: true, replies: [post({ id: "r3", title: null, body: "x" })] }));
    expect(html).toContain(">Pin<");
    expect(html).toContain(">Close<");
    expect(html).toContain("Mark as answer");
    expect(html).toContain(">Remove<");
  });

  it("someone_outside_the_course_is_told_so", () => {
    const html = draw("/x", "/x", <OutsideCourse slug="intro-to-rust" />, () => {});
    expect(html).toContain("The discussion is for the course&#x27;s learners and instructors");
  });

  it("a_lesson_lists_its_own_threads", () => {
    const html = draw("/x", "/x", <LessonThreads slug="intro-to-rust" course="course-1" lesson="l1" />, (qc) => qc.setQueryData(keys.threads("intro-to-rust", "l1"), { moderator: false, threads: [post({ title: "About lesson one", lesson: "l1" })] }));
    expect(html).toContain("About lesson one");
    expect(html).toContain("Ask about this lesson");
  });

  it("the_reported_queue_names_post_reason_and_reporter", () => {
    const html = draw("/x", "/x", <Reported course="course-1" slug="intro-to-rust" />, (qc) => qc.setQueryData(keys.reported("course-1"), [{ id: "p9", thread: "p1", title: null, body: "Spam link", author_name: "Eve", author: "eve@school.test", report_reason: "Advertising", reported_by: "asha@school.test", removed: false, created_at: "2026-11-02T10:00:00.000Z" }]));
    expect(html).toContain("Spam link");
    expect(html).toContain("Reported by asha@school.test: Advertising");
    expect(html).toContain("Open the thread");
  });
});

describe("an uploaded video", () => {
  const video = (over = {}) => ({ src: "/api/app/lms/lessons/l2/video?exp=9&sig=abc", captions: "/api/app/lms/lessons/l2/captions?exp=9&sig=def", expires_at: 4102444800, length_seconds: 120, watch_percent: 80, seconds_watched: 30, percent_watched: "25.00", ...over });
  const lessonView = (v: ReturnType<typeof video> | null): LessonView => ({ ...article, lesson: { ...article.lesson, id: "l2", title: "Ownership on video", lesson_type: "Video", video_embed_url: null }, completed: false, video: v });
  const player = (v: LessonView, enrolled = true) =>
    draw("/learn/intro-to-rust/l2", learnRoute, <PlayerRoute />, (qc) => (qc.setQueryData(keys.course("intro-to-rust"), course({ chapters: chapters(["l1", "l2"]), my_enrollment: enrolled ? mine() : undefined })), qc.setQueryData(keys.lesson("l2"), v)));

  it("an_uploaded_video_draws_a_player_with_its_captions", () => {
    const html = player(lessonView(video()));
    expect(html).toContain("<video");
    expect(html).toContain("/api/app/lms/lessons/l2/video?exp=9&amp;sig=abc");
    expect(html).toContain("<track");
    expect(html).toContain("Watched 25%");
    expect(html).toContain("This lesson completes at 80%");
    expect(html).not.toContain("Complete and continue");
  });

  it("a_linked_video_still_draws_its_frame", () => {
    const html = player({ ...lessonView(null), lesson: { ...lessonView(null).lesson, video_embed_url: "https://www.youtube-nocookie.com/embed/abcdefghijk" } });
    expect(html).toContain("<iframe");
    expect(html).not.toContain("<video");
  });

  it("a_free_preview_plays_without_reporting", () => {
    const html = player(lessonView(video()), false);
    expect(html).toContain("<video");
    expect(html).not.toContain("Watched 25%");
  });
});

describe("grading answers", () => {
  const def = { title: "Essay", criteria: [{ criterion: "Argument" }, { criterion: "Style" }], levels: [{ criterion: "Argument", level: "Strong", points: "6" }, { criterion: "Argument", level: "Weak", points: "2" }, { criterion: "Style", level: "Clear", points: "4" }, { criterion: "Style", level: "Muddled", points: "1" }], max_points: "10" };
  const waiting = (over: Partial<WaitingAttempt> = {}): WaitingAttempt => ({ attempt: "att1", number: "A-1", quiz_title: "Physics essay", course: { id: "course-1", title: "Physics" }, learner_name: "Asha Rao", submitted_at: "2026-11-01T10:00:00.000Z", questions: ["q1"], graded_by_me: [], ...over });
  const review = (rubric: typeof def | null, over = {}): ReviewedAttempt => ({ attempt: "att1", learner_name: "Asha Rao", status: "Awaiting Grading", answers: [{ question: "q1", question_text: "Why is the sky blue?", question_type: "Essay", points: "4.00", response: ["Rayleigh scattering."], points_awarded: null, rubric, by_person: true, comment: null, rubric_result: null, ...over }] });
  const queue = (w: WaitingAttempt[], r: ReviewedAttempt | null, search = "?grade=att1:q1") =>
    draw(`/teaching/course-1${search}`, "/teaching/:course", <Grading course="course-1" />, (qc) => (qc.setQueryData(["lms", "grading", "course-1"], []), qc.setQueryData(keys.waiting, w), r && qc.setQueryData(["lms", "review", "att1"], r)));

  it("the_queue_lists_answers_that_wait_beside_submissions", () => {
    const html = queue([waiting(), waiting({ attempt: "att2", course: { id: "other", title: "Other" } })], review(null));
    expect(html).toContain("Physics essay");
    expect(html).toContain("Answer");
    expect(html).not.toContain("att2");
    expect(html).toContain("Rayleigh scattering.");
    expect(html).toContain("Points out of 4");
  });

  it("an_answer_with_a_rubric_offers_levels_not_a_points_box", () => {
    const html = queue([waiting()], review(def));
    expect(html).toContain("Strong");
    expect(html).toContain("Muddled");
    expect(html).toContain('type="radio"');
    expect(html).not.toContain("Points out of");
    expect(html).toContain("About 0 of 4 points");
  });

  it("an_answer_i_graded_waits_for_someone_else", () => {
    const html = queue([waiting({ questions: ["q1", "q2"], graded_by_me: ["q1"] })], review(null), "?grade=att1:q2");
    expect(html).toContain("Graded by you: waiting for another grader");
  });

  it("an_assignment_with_a_rubric_is_graded_by_levels", () => {
    const sub = { id: "s1", version: 1, assignment: "as1", assignment_title: "Report", learner: "asha@school.test", learner_name: "Asha Rao", submission_no: 1, submitted_at: "2026-11-01T10:00:00.000Z", late: false, answer: "My report", attachment: null, max_score: "20.00" };
    const html = draw("/teaching/course-1?grade=s1", "/teaching/:course", <Grading course="course-1" />, (qc) => (qc.setQueryData(["lms", "grading", "course-1"], [sub]), qc.setQueryData(keys.waiting, []), qc.setQueryData(["lms", "assignment", "as1"], { max_score: "20.00", passing_score: "10.00", rubric: "r1" }), qc.setQueryData(keys.rubric("r1"), def)));
    expect(html).toContain("Strong");
    expect(html).not.toContain("Score out of");
  });

  it("a_learner_sees_the_filled_rubric_on_a_graded_submission", () => {
    const html = render(
      <AssignmentPanel
        state={{ id: "as1", title: "Report", instructions: null, submission_type: "Text", max_score: "20.00", passing_score: "10.00", due_date: null, overdue: false, accept_late: true, allow_resubmission: false, max_submissions: 0, passed: true, can_submit: false, reason: null, submissions: [{ id: "s1", number: null, submission_no: 1, status: "Graded", score: "14.00", passed: true, submitted_at: "2026-11-01T10:00:00.000Z", late: false, feedback: "Good", rubric: { criteria: [{ criterion: "Argument", level: "Strong", points: "6" }], points: "14", max: "20" } }] } as never}
        lessonId="l9"
        onProgress={() => {}}
      />,
    );
    expect(html).toContain("Argument");
    expect(html).toContain("Strong");
    expect(html).toContain("14 of 20");
  });

  it("a_learner_sees_the_filled_rubric_in_a_quiz_review", () => {
    const quiz: QuizState = { id: "q1", title: "Q", description: null, passing_percentage: "70", time_limit_minutes: 0, questions: 1, max_attempts: 0, attempts_used: 1, attempts_left: null, best_percentage: null, passed: false, in_progress: null };
    const base = attempt().answers[0];
    const done = attempt({ status: "Submitted", score: "4", percentage: "100", answers: [{ ...base, question_type: "Essay", options: null, by_person: true, response: "My essay", points_awarded: "4.00", is_correct: true, rubric_result: { criteria: [{ criterion: "Argument", level: "Strong", points: "6" }], points: "6", max: "6" } }] });
    const html = render(<Result attempt={done} late={false} quiz={quiz} starting={false} onAgain={() => {}} onBack={() => {}} />);
    expect(html).toContain("Argument");
    expect(html).toContain("6 of 6");
  });
});

describe("announcements", () => {
  const notices = [{ id: "n1", title: "Lab moved", body: "The lab is on **Friday**.", author_name: "Tara", sent_at: "2026-11-02T10:00:00.000Z" }, { id: "n0", title: "Welcome", body: "Hello all.", author_name: "Tara", sent_at: "2026-11-01T10:00:00.000Z" }];
  const page = (c: CoursePage) => draw("/course/intro-to-rust", "/course/:ref", <CourseRoute />, (qc) => (qc.setQueryData(keys.course("intro-to-rust"), c), qc.setQueryData(keys.announcements("intro-to-rust"), { announcements: notices, author: false })));

  it("a_course_page_shows_its_announcements_to_someone_enrolled", () => {
    const html = page(course({ my_enrollment: mine() }));
    expect(html).toContain("Announcements");
    expect(html).toContain("Lab moved");
    expect(html).toContain("<strong>Friday</strong>");
    expect(html).toContain("Welcome");
  });

  it("a_course_page_shows_none_to_a_visitor", () => {
    expect(page(course({ my_enrollment: undefined }))).not.toContain("Lab moved");
  });
});

describe("learning paths", () => {
  const page = (over: Partial<PathPage> = {}): PathPage => ({
    path: { id: "p1", title: "Rustacean", summary: "From basics to advanced", description: "Take these in order.", ordered: true },
    progress: { id: "g1", status: "Active", completed_at: null },
    courses: [
      { course: "c1", slug: "basics", title: "Rust Basics", state: "Completed", reason: null },
      { course: "c2", slug: "advanced", title: "Advanced Rust", state: "Locked", reason: "complete Rust Basics first" },
    ],
    ...over,
  });
  const show = (p: PathPage) => draw("/path/p1", "/path/:id", <PathRoute />, (qc) => qc.setQueryData(keys.path("p1"), p));

  it("a_path_page_shows_each_course_and_why_one_is_locked", () => {
    const html = show(page());
    expect(html).toContain("Rustacean");
    expect(html).toContain("Completed");
    expect(html).toContain("Locked");
    expect(html).toContain("complete Rust Basics first");
    expect(html).toContain('href="/course/basics"');
    expect(html).toContain("You are on this path");
    expect(html).not.toContain("Join path");
  });

  it("a_path_not_joined_offers_to_join_and_a_completed_one_says_so", () => {
    expect(show(page({ progress: null }))).toContain("Join path");
    expect(show(page({ progress: { id: "g1", status: "Completed", completed_at: "2026-11-02T10:00:00.000Z" } }))).toContain("Path completed");
  });
});

describe("cohort waitlists and venues", () => {
  const cohort = (over: Partial<CoursePage["cohorts"][number]> = {}): CoursePage["cohorts"][number] => ({ id: "k1", title: "Spring", start_date: "2026-11-01", end_date: "2027-02-01", places: { capacity: 1, taken: 1, free: 0 }, waitlist: true, waiting: 2, my_waitlist: null, ...over });
  const show = (cohorts: CoursePage["cohorts"]) => draw("/course/intro-to-rust", "/course/:ref", <CourseRoute />, (qc) => qc.setQueryData(keys.course("intro-to-rust"), { ...course(), can_enroll: true, my_enrollment: undefined, cohorts }));

  it("a_full_cohort_with_a_waitlist_offers_to_join", () => {
    const html = show([cohort()]);
    expect(html).toContain("Full: 2 waiting");
    expect(html).not.toContain("disabled");
  });

  it("a_full_cohort_without_a_waitlist_stays_closed", () => {
    const html = show([cohort({ waitlist: false })]);
    expect(html).toContain("Full");
    expect(html).toContain("disabled");
  });

  it("someone_waiting_sees_their_place", () => {
    const html = show([cohort({ my_waitlist: { entry: "w1", position: 2 } })]);
    expect(html).toContain("You are number 2 on the waitlist for Spring");
    expect(html).toContain("Leave the waitlist");
  });
});

describe("venues", () => {
  it("a_session_in_a_room_says_where", () => {
    const html = render(<SessionWhere venue={{ name: "Main Hall", room: "A1", address: "1 High Street", directions: "Second door on the left" }} />);
    expect(html).toContain("Main Hall, A1");
    expect(html).toContain("1 High Street");
    expect(html).toContain("Directions");
    expect(html).toContain("Second door on the left");
    expect(render(<SessionWhere venue={null} />)).toBe("");
  });
});

describe("peer review", () => {
  const rubric = { title: "Essay", criteria: [{ criterion: "Argument" }], levels: [{ criterion: "Argument", level: "Strong", points: "6" }, { criterion: "Argument", level: "Weak", points: "2" }], max_points: "6" };
  const page = (over: Partial<ReviewPage> = {}): ReviewPage => ({
    review: { id: "r1", status: "Assigned", score: null, comment: null, rubric_result: null },
    assignment: { title: "Essay", instructions: "Write about **borrowing**.", max_score: "100", rubric: null },
    work: { answer: "Borrowing lends a value.", file: "/api/app/lms/reviews/r1/file", author_name: null },
    ...over,
  });
  const show = (p: ReviewPage) => draw("/reviews/r1", "/reviews/:id", <ReviewView id="r1" />, (qc) => qc.setQueryData(keys.review("r1"), p));

  it("my_learning_lists_reviews_to_do", () => {
    const html = draw("/", "/", <ReviewsToDo />, (qc) => qc.setQueryData(keys.reviews, [
      { id: "r1", status: "Assigned", done_at: null, course: { slug: "w", title: "Writing" }, assignment: { id: "a", title: "Essay" } },
      { id: "r2", status: "Done", done_at: "2026-11-02T10:00:00.000Z", course: { slug: "w", title: "Writing" }, assignment: { id: "b", title: "Report" } },
    ]));
    expect(html).toContain("Reviews to do");
    expect(html).toContain('href="/reviews/r1"');
    expect(html).not.toContain("Report");
  });

  it("my_learning_draws_no_section_without_any", () => {
    expect(draw("/", "/", <ReviewsToDo />, (qc) => qc.setQueryData(keys.reviews, []))).toBe("");
  });

  it("a_review_page_shows_the_work_and_asks_for_a_comment", () => {
    const html = show(page());
    expect(html).toContain("Borrowing lends a value.");
    expect(html).toContain("Open the file");
    expect(html).toContain('rel="noopener noreferrer"');
    expect(html).toContain("Your review");
    expect(html).toContain("Score out of 100");
    expect(html).toContain("Send review");
  });

  it("the_review_page_offers_the_rubric_when_the_assignment_has_one", () => {
    const html = show(page({ assignment: { title: "Essay", instructions: null, max_score: "100", rubric } }));
    expect(html).toContain('role="radiogroup"');
    expect(html).toContain("Strong");
    expect(html).not.toContain("Score out of");
  });

  it("an_anonymous_review_names_nobody", () => {
    expect(show(page())).toContain("Anonymous");
    expect(show(page({ work: { answer: "x", file: null, author_name: "Asha Rao" } }))).toContain("Asha Rao");
  });

  it("a_done_review_is_read_only", () => {
    const html = show(page({ review: { id: "r1", status: "Done", score: "80", comment: "Clear argument.", rubric_result: null } }));
    expect(html).toContain("Clear argument.");
    expect(html).toContain("Sent");
    expect(html).not.toContain("<textarea");
  });

  it("an_author_sees_how_many_reviews_are_in_and_reads_them_after_the_grade", () => {
    const s = { id: "s1", number: null, submission_no: 1, status: "Graded" as const, score: "80", passed: true, submitted_at: null, late: false, feedback: null, peer_reviews: { asked: 2, done: 1, shown: [{ score: "70", comment: "Needs examples.", rubric_result: null, reviewer_name: null }] } };
    const html = render(<PeerReviewsOfWork s={s} />);
    expect(html).toContain("1 of 2 peer reviews in");
    expect(html).toContain("A classmate");
    expect(html).toContain("Needs examples.");
    expect(render(<PeerReviewsOfWork s={{ ...s, peer_reviews: { asked: 0, done: 0, shown: [] } }} />)).toBe("");
  });
});

describe("group work", () => {
  const state = (over: Partial<AssignmentState> = {}): AssignmentState => ({
    id: "a1", title: "Project", instructions: null, submission_type: "Text", max_score: "100", passing_score: "50", due_date: null, overdue: false, accept_late: true,
    allow_resubmission: true, max_submissions: 0, passed: false, can_submit: false, reason: "your group's work is waiting to be graded: Ben handed it in", submissions: [],
    group: { id: "g1", name: "Alpha", members: ["Asha Rao", "Ben Lee"], waiting_by: "Ben Lee" }, ...over,
  });
  it("a_member_sees_their_group_and_who_handed_in", () => {
    const html = render(<AssignmentPanel state={state()} lessonId="l1" onProgress={() => {}} />);
    expect(html).toContain("Group work: Alpha");
    expect(html).toContain("Asha Rao, Ben Lee");
    expect(html).toContain("Ben Lee handed in for your group");
    expect(html).not.toContain("<textarea");
  });
  it("a_copied_result_is_marked", () => {
    const s = { id: "s2", number: null, submission_no: 1, status: "Graded" as const, score: "80", passed: true, submitted_at: null, late: false, feedback: null, copied: true };
    const html = render(<AssignmentPanel state={state({ submissions: [s], group: { id: "g1", name: "Alpha", members: ["Asha Rao"], waiting_by: null }, passed: true })} lessonId="l1" onProgress={() => {}} />);
    expect(html).toContain("Your group&#x27;s result");
  });
});

describe("the grader's side", () => {
  it("an_instructor_sees_reviews_with_names_and_can_assign", () => {
    const html = draw("/", "/", <PeerReviewsPanel submission="s1" />, (qc) => qc.setQueryData(["lms", "peer-reviews", "s1"], [{ id: "p1", reviewer_name: "Ben Lee", status: "Done", score: "70", comment: "Needs examples.", rubric_result: null, done_at: null }]));
    expect(html).toContain("Peer reviews (1)");
    expect(html).toContain("Ben Lee");
    expect(html).toContain("Needs examples.");
    const tools = draw("/", "/", <AssignTools course="c1" />, (qc) => qc.setQueryData(["lms", "assignment-tools", "c1"], [{ id: "a1", title: "Essay", peer_reviews: 2, group_work: false }, { id: "a2", title: "Plain", peer_reviews: 0, group_work: false }]));
    expect(tools).toContain("Assign peer reviews: Essay");
    expect(tools).not.toContain("Plain");
  });

  it("the_grader_sees_the_group", () => {
    const html = draw("/", "/", <GroupLine group="g1" />, (qc) => qc.setQueryData(["lms", "group", "g1"], { group_name: "Alpha", members: [{ learner_name: "Asha Rao", learner: "asha@x.test" }, { learner_name: null, learner: "ben@x.test" }] }));
    expect(html).toContain("Group work: Alpha");
    expect(html).toContain("Asha Rao, ben@x.test");
    const tools = draw("/", "/", <AssignTools course="c2" />, (qc) => qc.setQueryData(["lms", "assignment-tools", "c2"], [{ id: "a3", title: "Project", peer_reviews: 0, group_work: true }]));
    expect(tools).toContain("/e/LmsAssignmentGroup");
  });
});
