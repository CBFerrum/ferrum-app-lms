# lms_hr: Learn and People

Package `lms_hr` (depends on `lms` and `hr`; logic in `src/hr.rs` of the `ferrum-app-lms` crate), shipped as the connector
app **Learn and People** (`connectors/hr/app.yaml`). Learn reads and writes no table of HR.

## What it does

When a learner completes a course, in the transaction of the completion, Learn asks HR (through the platform's gate) to
record the training:

| Operation of HR | Version | What Learn sends |
|---|---|---|
| `hr.company.find_employee` | `^0.14` | each company's id and the learner's sign-in address; HR answers the employee's id and nothing else |
| `hr.employee.record_training` | `^0.14` | the course's title as the training's name, `source` = `lms:<enrolment id>`, today's date and, when the course gives a certificate, the day it expires |

A completion is recorded once: the key `training:<enrolment id>`, and HR's own rule of one record for an employee and a source.
A recertification is a new enrolment and so a new record. Someone who is not an employee completes as usual and nothing is
recorded. If HR refuses (a version outside the range, a rule of its own) the completion stands and the refusal is logged.

Without this connector, completing a course writes nothing to HR.
