# lms_forms: Learn and Forms

Package `lms_forms` (depends on `lms` and `forms`; logic in `src/evaluation.rs` of the `ferrum-app-lms` crate), shipped as
the connector app **Course Evaluations** (`connectors/forms/app.yaml`). Learn reads and writes no table of Forms.

## What it does

When a learner completes a course, in the transaction of the completion, Learn asks Forms (through the platform's gate) to
send the evaluation survey the course names, or else the one Learn Settings name:

| Operation of Forms | Version | What Learn sends |
|---|---|---|
| `forms.form.send_survey` | `^0.2` | the form, `event_key` = `course-evaluation:<enrolment id>:<cycle>`, the learner's address and name, the enrolment as the subject |

One invitation per completion: the same key is a repeat; a recertification (a new cycle) is asked again. When Forms says
the survey was answered (`forms.survey_answered` about an `LmsEnrollment`), the score goes on the enrolment (its latest
revision only) and the course keeps how many answered and the average score. A survey Forms refuses (not published, no
right) never stops the completion; the refusal is logged.

Without this connector, completing a course asks nothing.
