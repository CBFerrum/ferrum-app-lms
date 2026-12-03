// What Learn's endpoints answer (src/site.rs, enrollment.rs, quiz.rs, assignment.rs and the
// package README). Decimals arrive as strings and stay strings until they are shown.

export type LessonType = "Article" | "Video" | "Document" | "Quiz" | "Assignment" | "SCORM" | "xAPI" | "LTI" | "Live";
export type Level = "Beginner" | "Intermediate" | "Advanced";
export type EnrollmentStatus = "Active" | "Completed" | "Withdrawn";
export type QuestionType = "Single Choice" | "Multiple Choice" | "True/False" | "Short Answer" | "Numeric" | "Ordering" | "Matching" | "Fill in the Blanks" | "Essay" | "File Upload";

/** A lesson as an outline lists it. `completed` and the quiz and assignment links are the
 *  signed-in outline's; the public page leaves them out. */
export interface OutlineLesson {
  id: string;
  title: string;
  lesson_type: LessonType;
  duration_minutes: number;
  is_preview: boolean;
  required: boolean;
  quiz?: string | null;
  assignment?: string | null;
  completed?: boolean;
  completed_at?: string | null;
}

export interface OutlineChapter {
  id: string;
  title: string;
  summary?: string | null;
  lessons: OutlineLesson[];
}

/** The enrolment's standing, as the course page gives it. */
export interface Progress {
  enrollment: string;
  status: EnrollmentStatus;
  progress_percent: string | null;
  completed_lessons: number | null;
  total_lessons: number | null;
  cohort: string | null;
  certificate: string | null;
}

export interface Places {
  capacity: number;
  taken: number;
  /** Null: no limit. */
  free: number | null;
}

export interface CohortInfo {
  id: string;
  title: string;
  start_date: string;
  end_date: string;
  places: Places;
  /** The cohort keeps a waitlist: a full one can be joined. */
  waitlist?: boolean;
  waiting?: number;
  /** The reader's own place on the list. */
  my_waitlist?: { entry: string; position: number } | null;
}

/** Where a live session is held. */
export interface Venue {
  name: string;
  room: string | null;
  address: string | null;
  directions: string | null;
}

export interface Session {
  session: string;
  title: string;
  starts_at: string;
  local_start: string;
  time_zone: string;
  duration_minutes: number;
  join_url: string | null;
  cohort: string;
  cohort_title: string;
  course_title: string;
  venue?: Venue | null;
}

/** A course in a catalog. */
/** A price where courses are sold (Paid Courses): a decimal string and the currency's code. */
export interface Price {
  amount: string;
  currency: string | null;
}

export type PurchaseStatus = "Awaiting Payment" | "Paid" | "Cancelled" | "Refund Requested";

export interface Purchase {
  id: string;
  number: string | null;
  status: PurchaseStatus;
  amount: string | null;
  paid_at: string | null;
  /** The store's request for the money; its address while it is still due. */
  payment: { status: string; payment_url: string | null } | null;
}

/** A paid course as the signed-in learner sees it. */
export interface Sale {
  price: Price;
  purchase: Purchase | null;
  /** They have paid for it (and not been refunded). */
  paid: boolean;
  can_buy: boolean;
}

export interface Card {
  id: string;
  slug: string;
  title: string;
  summary: string | null;
  cover_image: string | null;
  level: Level | null;
  tags: string[];
  estimated_hours: string | null;
  lessons: number;
  total_minutes: number;
  certificate: boolean;
  published_at: string | null;
  visibility: "Internal" | "Public";
  category: { id: string; name: string | null } | null;
  instructors: string[];
  /** Where courses are sold: nothing for a free course. */
  price?: Price | null;
  /** The signed-in catalog's: the caller's own enrolment. */
  my_enrollment?: { id: string; status: EnrollmentStatus; progress_percent: string | null } | null;
}

export interface CoursePage extends Omit<Card, "my_enrollment" | "lessons"> {
  lessons: number | null;
  description: string | null;
  self_enrollment: boolean;
  prerequisites: { id: string; slug: string; title: string }[];
  cohorts: CohortInfo[];
  chapters: OutlineChapter[];
  /** Signed in: */
  can_enroll?: boolean;
  enroll_blockers?: string[];
  is_author?: boolean;
  my_enrollment?: Progress;
  next_lesson?: OutlineLesson | null;
  upcoming_sessions?: Session[];
  /** A paid course, signed in. */
  sale?: Sale | null;
  /** A paid course a subscription includes for the signed-in learner (Course Subscriptions): enrolled without buying. */
  included?: boolean;
  /** Where a learner who is not included subscribes, when the workspace says. */
  subscribe_url?: string | null;
  /** The public page: how a visitor signs up for the course, when the workspace takes it (src/signup.rs `offer`). */
  signup?: { role: string; passes: Record<string, unknown> } | null;
}

export interface Path {
  id: string;
  title: string;
  summary: string | null;
  courses: number;
}

/** A course on a path page: the server's state and, for a locked one, why. */
export interface PathCourse {
  course: string;
  slug: string | null;
  title: string;
  state: "Completed" | "In progress" | "Open" | "Locked";
  reason: string | null;
}

export interface PathPage {
  path: { id: string; title: string; summary: string | null; description: string | null; ordered: boolean };
  progress: { id: string; status: "Active" | "Completed"; completed_at: string | null } | null;
  courses: PathCourse[];
}

export interface CatalogPage {
  courses: Card[];
  next_cursor: string | null;
  learning_paths?: Path[];
}

export interface LessonBody {
  id: string;
  title: string;
  lesson_type: LessonType;
  chapter?: string;
  course?: string;
  content: string | null;
  video_url?: string | null;
  video_embed_url: string | null;
  file_url: string | null;
  duration_minutes: number | null;
  is_preview?: boolean;
  required?: boolean;
}

export interface QuizState {
  id: string;
  title: string;
  description: string | null;
  passing_percentage: string;
  time_limit_minutes: number;
  questions: number;
  /** 0: no limit. */
  max_attempts: number;
  attempts_used: number;
  attempts_left: number | null;
  best_percentage: string | null;
  passed: boolean;
  in_progress: { attempt: string; deadline: string | null } | null;
}

export interface SubmissionRow {
  id: string;
  number: string | null;
  submission_no: number;
  status: "Submitted" | "Graded" | "Needs Revision";
  score: string | null;
  passed: boolean;
  submitted_at: string | null;
  late: boolean;
  feedback: string | null;
  /** The filled rubric of a graded submission (the server names it `rubric`: src/assignment.rs:400). */
  rubric?: RubricResult | null;
  /** Peer reviews of this work (none when the assignment asks for none). */
  peer_reviews?: PeerReviews | null;
  /** A member's copy of their group's result. */
  copied?: boolean;
}

/** A review given to the reader (`reviews`). */
export interface ReviewRow { id: string; status: "Assigned" | "Done"; done_at: string | null; course: { slug: string; title: string }; assignment: { id: string; title: string } }
export interface ReviewPage {
  review: { id: string; status: "Assigned" | "Done"; score: string | null; comment: string | null; rubric_result: RubricResult | null };
  assignment: { title: string; instructions: string | null; max_score: string; rubric: RubricDef | null };
  work: { answer: string | null; file: string | null; author_name: string | null };
}
export interface PeerReviews { asked: number; done: number; shown: { score: string | null; comment: string | null; rubric_result: RubricResult | null; reviewer_name: string | null }[] }
/** The reader's group for a group assignment. */
export interface WorkGroup { id: string; name: string; members: string[]; waiting_by: string | null }

export interface AssignmentState {
  id: string;
  title: string;
  instructions: string | null;
  submission_type: "Text" | "File" | "Text or File";
  max_score: string;
  passing_score: string;
  due_date: string | null;
  overdue: boolean;
  accept_late: boolean;
  allow_resubmission: boolean;
  max_submissions: number;
  passed: boolean;
  can_submit: boolean;
  reason: string | null;
  submissions: SubmissionRow[];
  group?: WorkGroup | null;
}

/** What Learn's player needs to run a SCORM lesson (none until its package is in). */
export interface ScormPlayer {
  version: "1.2" | "2004";
  /** The package's launch file, below the lesson's address on this server. */
  launch_url: string;
  mastery_score: string | null;
  /** The enrolled learner, as the package knows them; none for an instructor's preview. */
  learner: { id: string; name: string } | null;
  /** What the package saved last time (to resume). */
  saved: { cmi: Record<string, unknown>; status: string } | null;
}

/** What Learn's player needs to launch an xAPI lesson. */
export interface XapiPlayer {
  launch_url: string;
  /** Learn's xAPI endpoint for the lesson, on this server. */
  endpoint: string;
  activity_id: string;
  actor: Record<string, unknown>;
  /** The enrolment, as the package's registration; none for an instructor's preview. */
  registration: string | null;
  preview: boolean;
}

/** What `scorm_commit` answers. */
export interface ScormSaved {
  status: string;
  score_percent: string | null;
  completed: boolean;
  progress: CompletionSummary | null;
}

/** A lesson as a learner (or an author) opens it. */
export interface LessonView {
  lesson: LessonBody;
  completed: boolean;
  completed_at?: string | null;
  quiz?: QuizState;
  assignment?: AssignmentState;
  scorm?: ScormPlayer | null;
  xapi?: XapiPlayer | null;
  /** An uploaded video: its signed links and what this learner has watched (src/media.rs:70-74). */
  video?: VideoPlayer | null;
  /** An LTI lesson: its tool, and where the launch starts (a new window). */
  lti?: { tool_name: string | null; launch_url: string; sends_grades: boolean } | null;
  /** A Live lesson: the sessions that credit it, the learner's cohort's (every cohort's for an author). */
  live?: LiveSession[];
}

/** A live session of a Live lesson, with the viewer's own join link and what was recorded of them. */
export interface LiveSession {
  session: string;
  cohort: string;
  title: string;
  starts_at: string;
  duration_minutes: number;
  /** The meeting's link for this viewer, else the one typed on the session. */
  join_url: string | null;
  has_meeting: boolean;
  /** Null until the session has been read or marked. */
  attended: boolean | null;
  minutes: number | null;
  venue?: Venue | null;
}

/** What `session_attendance` answers: the learners recorded so far. */
export interface SessionAttendance {
  session: string;
  title: string | null;
  has_meeting: boolean;
  learners: { learner: string; attended: boolean; minutes: number; source: "Meeting" | "Instructor"; marked_at: string }[];
}

/** What an enrolment rule's `preview` answers. */
export interface RulePreview {
  matching: number;
  would_enrol: number;
  enrolments: number;
  open_courses: number;
  already_enrolled: number;
  switched_on: boolean;
}

/** An enrolment's due date and cycle, as the learner reads their own records. */
export interface EnrolmentDue {
  id: string;
  due_date: string | null;
  cycle: number | null;
}

/** What `complete_lesson` answers. */
export interface CompletionSummary {
  enrollment: string;
  status: EnrollmentStatus;
  progress_percent: string | null;
  completed_lessons: number | null;
  total_lessons: number | null;
  completed_at: string | null;
  certificate: string | null;
  newly_completed: boolean;
}

// ───────────────────────────── quizzes ─────────────────────────────

export type AttemptStatus = "In Progress" | "Awaiting Grading" | "Submitted" | "Timed Out";

/** What the server keeps for an answer (src/grading.rs:142-207): option keys, blanks, pairs, text or a file's path. */
export type Response = string[] | (string | null)[] | Record<string, string> | string | null;
/** What a revealed row shows (src/quiz.rs:428-447). */
export type CorrectAnswer = string[] | string[][] | { answer: string; tolerance: string } | { item: string; matches: string }[] | null;

export interface AttemptAnswer {
  question: string;
  question_text: string;
  question_type: QuestionType;
  options: { key: string; text: string }[] | null;
  points: string;
  response: Response;
  is_correct: boolean;
  points_awarded: string | null;
  /** Shown once the quiz reveals answers. */
  correct_answer: CorrectAnswer;
  /** The right-hand side of a Matching question's pairs. */
  choices?: { key: string; text: string }[] | null;
  /** How many blanks a Fill in the Blanks question has. */
  blanks?: number | null;
  /** A person grades this answer (Essay, File Upload). */
  by_person?: boolean;
  comment?: string | null;
  /** A graded answer's filled rubric. */
  rubric_result?: RubricResult | null;
  explanation: string | null;
}

export interface Attempt {
  id: string;
  quiz: string;
  quiz_title: string;
  attempt_no: number;
  status: AttemptStatus;
  started_at: string;
  submitted_at?: string | null;
  deadline: string | null;
  time_limit_minutes: number;
  passing_percentage: string;
  max_score: string;
  score?: string | null;
  percentage?: string | null;
  passed: boolean;
  answers: AttemptAnswer[];
  /** The server's count of seconds to the deadline when it answered; null without a limit.
   *  Only actions' answers carry it. */
  seconds_left?: number | null;
  version?: number;
}

export interface SubmitResult {
  attempt: Attempt;
  status: AttemptStatus;
  score: string;
  max_score: string;
  percentage: string;
  passed: boolean;
  late_answers_ignored: boolean;
}

/** A finished attempt in a quiz's history. */
export interface AttemptRow {
  id: string;
  attempt_no: number;
  status: AttemptStatus;
  percentage: string | null;
  score: string | null;
  max_score: string | null;
  passed: boolean;
  submitted_at: string | null;
}

// ───────────────────────────── dashboards ─────────────────────────────

export interface MyCourse {
  enrollment: string;
  course: { id: string; slug: string; title: string; cover_image: string | null };
  status: EnrollmentStatus;
  progress_percent: string | null;
  completed_lessons: number;
  total_lessons: number;
  enrolled_on: string | null;
  last_activity_at: string | null;
  completed_at: string | null;
  next_lesson: OutlineLesson | null;
  cohort: { id: string; title: string | null } | null;
  certificate: { id: string; number: string | null; verification_code: string | null } | null;
}

export interface DueAssignment {
  assignment: string;
  title: string;
  course: { id: string; title: string };
  lesson: string;
  due_date: string | null;
  status: "Not Submitted" | "Submitted" | "Needs Revision" | "Failed";
  overdue: boolean;
}

export interface MyCertificate {
  id: string;
  number: string | null;
  course_title: string;
  verification_code: string | null;
}

export interface MyPath {
  id: string;
  title: string;
  courses: number;
  completed: number;
  progress_percent: string;
}

export interface Dashboard {
  courses: MyCourse[];
  due_assignments: DueAssignment[];
  upcoming_sessions: Session[];
  certificates: MyCertificate[];
  learning_paths: MyPath[];
}

export interface TeachingCourse {
  id: string;
  slug: string;
  title: string;
  status: "Draft" | "Published" | "Archived";
  enrolled: number;
  active: number;
  completed: number;
  completion_rate: string;
  average_progress: string;
  submissions_to_grade: number;
}

export interface RosterLearner {
  enrollment: string;
  number: string | null;
  learner: string;
  learner_name: string | null;
  status: EnrollmentStatus;
  progress_percent: string | null;
  completed_lessons: number;
  total_lessons: number;
  enrolled_on: string | null;
  last_activity_at: string | null;
  completed_at: string | null;
  cohort: { id: string; title: string | null } | null;
  certificate: string | null;
  quizzes_passed: number;
  best_quiz_percentage: string | null;
  submissions_to_grade: number;
}

export interface Roster {
  course: { id: string; slug: string; title: string };
  enrolled: number;
  completed: number;
  completion_rate: string;
  learners: RosterLearner[];
}

/** The certificate check's answer. */
export interface CertificateCheck {
  valid: boolean;
  status: "Valid" | "Revoked" | "Expired" | "Superseded";
  number: string | null;
  expires_on?: string | null;
  learner_name: string | null;
  course_title: string | null;
  issued_on: string | null;
  issuer: string | null;
  verification_code: string;
}

// ───────────────────────────── the gradebook (src/gradebook.rs:232-248) ─────────────────────────────

export interface GradeMark { item: string; points: string | null; excused: boolean; late_days: number; late_penalty_percent: string; overridden: boolean; comment: string | null }
export interface GradeLearner { enrollment: string; learner: string; learner_name: string | null; marks: GradeMark[]; total_percent: string | null; grade: string | null }
export interface GradeItem { id: string; title: string; category: string; source: "Quiz" | "Assignment" | "Live Session" | "Manual"; max_points: string; released: boolean }
export interface GradeBook {
  course: { id: string; title: string; slug: string; min_grade_percent: string | null };
  categories: { category: string; weight: string; drop_lowest: number }[];
  items: GradeItem[];
  learners: GradeLearner[];
}

/** The entry behind a cell of the book, when someone marked it by hand. */
export interface GradeEntry { id: string; version: number; points: string | null; excused: boolean; comment: string | null }

// ───────────────────────────── discussions (src/discussion.rs:224-238) ─────────────────────────────

export interface Post {
  id: string; title: string | null; body: string | null; author_name: string | null; by_instructor: boolean; answer: boolean;
  pinned: boolean; closed: boolean; removed: boolean; replies: number; last_post_at: string | null; created_at: string;
  lesson: string | null; mine: boolean;
  // instructors only
  author?: string; reported?: boolean; report_reason?: string | null; removed_reason?: string | null; removed_by?: string | null;
}
export interface ThreadList { threads: Post[]; moderator: boolean }
export interface ThreadPage { thread: Post; replies: Post[]; following: boolean; moderator: boolean }
/** A reported post as the moderators' queue lists it. */
export interface ReportedPost { id: string; thread: string | null; title: string | null; body: string | null; author_name: string | null; author: string | null; report_reason: string | null; reported_by: string | null; removed: boolean; created_at: string }

export interface VideoPlayer { src: string; captions: string | null; expires_at: number; length_seconds: number; watch_percent: number | null; seconds_watched: number; percent_watched: string | null }
export interface VideoSaved { seconds_watched: number; percent_watched: string | null; completed: boolean }

// ───────────────────────────── grading answers (src/quiz.rs:838-880, src/site.rs grading queue) ─────────────────────────────

export interface RubricDef { title: string; criteria: { criterion: string; description?: string | null }[]; levels: { criterion: string; level: string; points: string; description?: string | null }[]; max_points: string }
export interface RubricResult { criteria: { criterion: string; level: string; points: string }[]; points: string; max: string }
export interface WaitingAttempt { attempt: string; number: string | null; quiz_title: string | null; course: { id: string; title: string }; learner_name: string | null; submitted_at: string | null; questions: string[]; graded_by_me: string[] }
/** One answer of an attempt as a grader reads it (`LmsQuizAttempt.review`). */
export interface ReviewedAnswer { question: string; question_text: string; question_type: QuestionType; points: string; response: unknown[]; points_awarded: string | null; rubric: RubricDef | null; by_person: boolean; comment: string | null; rubric_result: RubricResult | null }
export interface ReviewedAttempt { attempt: string; learner_name: string | null; status: AttemptStatus; answers: ReviewedAnswer[] }

/** A course announcement (src/announce.rs): what the course page shows, newest first. */
export interface Announcement { id: string; title: string; body: string; author_name: string | null; sent_at: string | null }
