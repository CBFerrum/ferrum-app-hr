# Changelog

## 0.27.0

- **The till's clock (HR-CLOCK-APP).** An app's check-in for the person at its screen finds their employee (`hr`
  0.14.1): another app (POS's clock) calls `hr.employee_checkin.create` and never names an employee.
- **Ledger postings go through ERP's operations (hr-interapp).** Claims, payroll runs and slips, and loans post with
  `accounting.company.post_entry` (merged and rounded by ERP) and reverse with `accounting.company.reverse_entries`
  (each reversal dated like its original), once per key; ERP's crate is a dev-dependency only. `hr_erp` 0.5.2 and
  `payroll_erp` 0.6.3 declare both uses; the connector `hr-erp` 0.6.0 needs HR 0.27 and ERP 0.44.
- **People dashboard (S8-A-HR).** `hr` 0.14.2 ships Studio items: headcount, joiners and leavers this month, leave days,
  joiners and leavers by month and people by department, with company and department filters, for HR Managers and HR
  Users; every figure is read with the viewer's own rights.
- **Offer and onboarding documents for signature (S11-C3).** New connector **HR and Sign** (`hr-sign` 0.1.0, package
  `hr_sign` 0.1.0): Send for Signature on a submitted offer (the offer letter's PDF, to the applicant) and Send
  Documents for Signature on an onboarding (one PDF pack), once per request through `sign.sign_request.create`; a
  signed offer is accepted, and both keep the sealed PDF; declined, expired, voided or failed, the record says so.
- **Engagement surveys (S11-C4).** New connector **HR and Forms** (`hr-forms` 0.1.0, package `hr_forms` 0.1.0) and
  entity Engagement Cycle: Send the Survey invites every active employee of the company (or a department) once through
  `forms.form.send_survey`, giving Forms an address and the department only; Results reads `forms.form.results` by
  department, where a group under Forms' minimum is not shown; HR keeps how many were asked, never who.
- **A new hire's mobile verified (HR-MOBILE).** New connector **HR and Telecom** (`hr-telecom` 0.1.0, package
  `hr_telecom` 0.1.0): Verify Mobile looks the number up; a mobile (or one Telecom cannot tell) gets a one-time code,
  a landline none; Enter the Code makes one attempt; Telecom's approval, checked against the verification's purpose and
  the number, marks the employee Verified once; a simulated approval outside a sandbox marks nothing; a changed number
  is unverified.

## 0.26.0

Packages `hr` 0.14.0, `payroll` 0.9.0. New entities Benefit Plan, Benefit Enrolment (and their tables Eligible
Employment Type, Dependant); new fields Overtime Rule's Paid As and Hours in a Pay Period, Overtime Request's Paid and
Paid Through, Employee Check-in's Sent Late; a connection description offered turned off; People is installable.

- **Benefits (hr-8).** Plans with eligibility and enrolment days; an employee enrols themselves inside them (HR at any
  time) with dependants; submitting makes the contributions repeating additional salaries, once each, from the first
  period not yet paid; End stops them with the last period paid; a paid enrolment is ended, not cancelled; a plan's
  money terms are fixed while an enrolment uses it. Dependants are erased with the employee.
- **Overtime paid (hr-10).** Compensation Pay on an Overtime Rule: hours x multiplier x (assignment base / hours in a
  pay period), rounded to the company currency, paid once as an additional salary in the day's period or the first not
  yet paid; cancelling the request takes it back until a slip paid it. Leave Type is needed only for Time Off rules.
- **Clocks (S14-13).** A person's own check-in finds their employee; Edge punches (`attendance.punch`) and a clock
  calling in (`hr_attendance_device`) become check-ins once.
- **Without a connection (S13-A2).** An employee's own check-in is refused more than five minutes ahead of the server's
  clock or older than seven days, for every caller (screens and API alike); one sent three minutes or more late says how
  late. People's home keeps check-ins on the device with the position taken then and sends them when it can.
- **Amounts at the currency's precision (hr-amount-precision).** A claim's amounts, a tax typed without a rate, an
  advance and the payment actions' amount are refused where typed when finer than the company currency.
- **Lists declared (declare-lists).** Holiday List's `weekdays` and Leave Policy's `employees` are declared list
  parameters.
- **Agents.** Every HR and payroll operation says what an agent may do; the decisions people make wait for a person.

## 0.25.3

Package `hr` 0.13.2. No interface change.

**The people directory as an operation (hr-people-op).** `hr.company.people` (an action on Company, hidden, a query)
answers the company's active employees by name, at most a limit (500 unless given, 5000 at most), filtered by
department, branch or designation (names, letter case aside) and by part of the name: each with name, designation,
department, branch, manager and work email, never phone, dates, pay or other records' ids. The sign-in address comes
only to a caller who reads it on every employee (HR managers and users, administrators, the system). Anyone who reads
Companies may ask, and any workspace role whose rule names the action; a portal person never. A package's role (the
Employee role, Intranet's) cannot name it until the platform's catalog sees actions that overlays add.

## 0.25.2

No package or database change.

**Reports read only what their caller reads (K0-7).** Each report's filters (department, designation, status,
document type, program, skill, roster, employee, leave type, payroll entry) are refused when the caller cannot read
the field they filter by, as a list refuses them. Headcount's grouping is refused the same way, and with none chosen it
groups by the first of Department, Designation, Branch, Grade, Employment Type and Gender the caller reads. A column of
a field the caller cannot read is left out of the columns, the rows and the totals; work anniversaries show only to
those who read the joining date.

## 0.25.1

Packages `hr` 0.13.1, `payroll_erp` 0.6.2. No interface change.

**Two actions that change their record need the right to change it (K0-6).** Job Offer's Create Employee (it links the
new employee on the offer) and Payroll Entry's Bank Payment File (it keeps each round's file on the run) were declared
for anyone who reads the record. Both now need write on it: HR managers and HR users make employees from offers as
before, payroll and HR managers make bank files; someone who only reads an offer or a run is refused and nothing
changes. A workspace role that only read runs and was used to fetch the bank file needs write on Payroll Entry.

## 0.25.0

Package `hr` 0.13.0 (a field group and two roles' rules change when the package's version moves). No interface change.

**Every field group closed (K0-5).** With the platform's rule that a group shows on a record only when the rule
reaching that record grants it (Ferrum #316, #317), every grouped field of HR is tested for every role of the four
packages alone and in pairs: reads, lists, filters and sorts, exports, the trail, writes, an appraisal's lines, the
reports and the bank payment file. The fault this closes: an HR user who also holds Employee read every employee's
bank details. Two leaks HR itself had are closed:
- A job opening carried its requisition's salary range in plain fields, so everyone holding Employee read the pay
  range the requisition keeps in `pay`. The opening's range is now in `pay`; **HR Manager** and **HR User** read and
  write it there (their Job Opening rules gain the group). **Employee** no longer sees an opening's range: a workspace
  that wants its people to see it grants `pay` on Job Opening to its Employee role.
- A report's column (tax id, bank details, dates of birth, identity and bank documents) and the bank payment file
  showed a group the caller held only through their own-record rule on everyone's rows. They show it now only to
  those who read it on every employee, or on rows that are all their own. The tax report reads no opening figures for
  a caller who cannot read them.

## 0.24.0

Package `hr` 0.12.0. New entities Overtime Rule and Overtime Request, the Overtime Approval workflow and two message
templates, made when the package's version moves. No interface change beyond the records frame.

**Overtime and time off in lieu (HR-04, first part).** Overtime rules are records: per company, for a shift or any,
on working days (hours worked beyond the shift's length after a grace) or on holidays and weekly offs (the span
between the first and last check-in), a leave type the hours become, hours per leave day, a multiplier, how long a
new credit lasts and a monthly cap. An employee asks for overtime on a day they worked; it is refused beyond what
attendance or check-ins recorded, for a day to come, or past the cap, and one request per day. The approver (or an HR
manager) approves through the Overtime Approval workflow (`hr.overtime_to_approve`, `hr.overtime_decided`); the
hours become leave days on the employee's allocation of that type covering the day, or a new allocation from the
day. Cancelling an approved request takes the days back, refused once they were taken. Pay for overtime through
payroll is planned separately (`gapclose/packets/hr-9/BRIEF.md`, section 13).

## 0.23.0

No package or database change; the interface is rebuilt.

**The roster grid.** People has a Roster tab (for those who may read rosters): `/people/roster` lists the rosters
with their state, and `/people/roster/{id}` shows a roster's people by its days, each cell the shift that day with
drafts, holidays, approved leave and default shifts told apart in words. A planner sets an empty day, changes or
removes a one-day draft, cancels a one-day shift (a longer one opens its record), fills a shift for everyone or one
person, and publishes (called again until nothing remains, with the progress shown; a refusal stops it and says how
many were published before). Everything goes through operations an agent can use: the Shift Roster report, the
shift assignment's record operations and the roster's Fill and Publish. Someone who may only read sees the grid
without buttons; an employee sees their own row. The grid is one tab stop: arrows, Home and End move, Enter opens.
The route table moved to `ui/src/routes.tsx` so that a test opens it.

## 0.22.0

Package `hr` 0.11.0. New entities Shift Roster and Shift Swap Request, two fields on Shift Assignment (Roster, Swap
Request), the Shift Swap Approval workflow and four message templates, made when the package's version moves.
Existing assignments keep working (attendance never reads the new fields). No interface change; the grid is next.

**Rosters and shift swaps, the server side.**
- A **Shift Roster** covers up to 62 days of a company, department or branch. **Fill with a Shift** gives each of its
  people without a shift in those days a draft assignment (at most 1,000 people a call); **Publish** submits the drafts
  of whole people, about 500 assignments a call (`remaining` says when to call again), tells each person once
  (`hr.roster_published`), and marks the roster Published when none is left. A publish that meets an overlap is
  refused with the person's name and publishes nothing. Once shifts are planned in it, a roster's company, department,
  branch and days cannot change.
- The **Shift Roster** report gives the people by days with each cell's shift, draft or submitted, default shift,
  holiday and approved leave, for the grid and for agents; an employee sees their own row.
- A **Shift Swap Request** exchanges two colleagues' shifts on one day: the colleague accepts or declines
  (`hr.shift_swap_asked`, `hr.shift_swap_to_approve`, `hr.shift_swap_decided`), the approver approves, and both
  shifts change in the approval's transaction, or neither does (refused when either shift changed since it was asked,
  the day has passed or is marked). Cancelling an approved swap puts both back. Only the employee asks for
  themselves; the colleague cannot edit or delete it.
- **Fixed:** two overlapping shift assignments of one employee submitted at the same moment both passed. Every save
  and submit of an assignment now locks its employee first.

## 0.21.1

Package `hr` 0.10.1. Three read-only fields on an appraisal's goals (From, From Record, Standing There), made when the
package's version moves. No interface change.

**A goal from another app.** `hr.appraisal.set_goal` (a hidden action on Appraisal, for Objectives' Add to Review,
processes and agents; its version is the `hr` package's, first 0.10.1) puts a record of another app into a draft
appraisal as a goal: one goal per reference (`reference_entity`, `reference_id`), so a second call updates its words
and note, and its weightage when given (a new goal starts at 0; the weightages must still total 100). HR, or an app's
declared use; an employee cannot add goals to their own appraisal this way, and a completed cycle takes none.

## 0.21.0

Package `hr` 0.10.0. New fields on Appraisal (Stage, Manager, the two sent-on times) and a unique index of one live
appraisal per employee and cycle, made when the package's version moves. Two backfills run once on upgrade:
appraisals made before stages are **Done** when submitted and **Manager Review** when draft (where HR left them,
waiting for scores), and a cycle still Not Started that already holds appraisals becomes **In Progress**. No interface
change beyond the records frame's new buttons.

**An appraisal cycle that starts, runs in stages and closes.** The cycle's status is now set only by its actions:
**Start the Cycle** (HR Manager) makes an appraisal for every active employee the cycle covers, or one department,
from a template, at most 500 a call (`remaining` says when to run **Create Appraisals** for the rest, which also
adds people who join later); **Close the Cycle** is refused while an appraisal in it is not signed off. A new
appraisal needs a started cycle, and a completed cycle takes no more changes (a cancel still works).

- Each appraisal moves Self Review → Manager Review → Sign-off → Done. **Send to My Manager** (the employee; every goal
  needs a self score), **Send for Sign-off** (the manager or HR; every goal needs a manager score), **Send Back** one
  stage with a reason; HR's submit is refused before Sign-off. A save never moves the stage.
- Who may change what is checked on every save: the employee only their self scores and comments at Self Review, the
  manager (the Manager field: the sign-in of the employee the person reports to, unless HR names someone) only manager
  scores, comments and remarks at Manager Review, HR anything. Managers reach the appraisals of those who report to them.
- Five message templates tell each person when it is their turn: `hr.appraisal_opened`, `hr.appraisal_to_review`,
  `hr.appraisal_to_sign_off`, `hr.appraisal_sent_back` (with the reason), `hr.appraisal_done`.

## 0.20.0

Package `hr` 0.9.0. New entity Skill and two tables (Skills on Employee, Skills Needed on Designation), made when the
package's version moves; both tables start empty. No interface change beyond the records frame's new form sections.

**Skills, and the matrix of what a job needs against what people hold.** HR keeps a list of skills, records each
employee's level (1 to 5, with when it was assessed and a note) and says which skills and levels a designation needs;
a skill is on a list once. The **Skills Matrix** report (Performance) shows, per active employee and each skill their
designation needs or they hold, the level needed, the level held and the gap; Gaps only keeps the shortfalls, and
`meta` counts the people and the gaps. An employee sees their own rows; levels change only with write on Employee
(HR Manager, HR User). With 0.18.0 and 0.19.0 this completes learning and training records.

## 0.19.0

Package `hr` 0.8.0. New fields on Training Program (Required For, Warn Days Before It Lapses) and Training Record
(Lapse Warning Sent On), made when the package's version moves; existing programs read as required for everyone and
warned 30 days ahead, existing records as not warned. No interface change.

**Mandatory training means something.** A mandatory program says who must hold it: each Required For line names a
department, designation, branch or employment type (a person fits when everything a line fills matches, and any
line does); no lines means every active employee of the program's company. A line naming nobody, or a department of
another company, is refused.

- **Training Compliance** (Performance): for each mandatory program and each person it is required for, the latest
  record says Missing, Expired, Expiring (within Days Ahead, else the program's warning days, else 30) or Valid,
  with counts. HR, a process or an agent runs it; an employee sees their own rows.
- **A warning before a training lapses.** The upkeep tells the holder once, the program's warning days before the
  record's last valid day, through the message template `hr.training_expiring`, and the HR managers too when the
  program is mandatory. A record already lapsed when this release arrives, or taken again since, is not announced.
  The mark and the message commit together, and two runs at once send one warning.

## 0.18.0

Package `hr` 0.7.0. A new field and unique index on Training Record (made when the package's version moves; records that
exist keep an empty source and stay as they are). No interface change.

**A completed training is recorded through the gate.** The operation `hr.employee.record_training` (a hidden action
on Employee, for other apps, processes and agents; its version is the `hr` package's, first 0.7.0) records "this
employee completed this training on this day, valid until then": the program of that name is used, or made in the
employee's company, and validity comes from the program unless given. An employee has one record per source (the
caller's own reference, such as `lms:<enrolment id>`), held by a unique index beyond the receipt's life: a call with
the same source answers the first record (`created: false`). Rights: write on Employee (HR Manager, HR User), or an
app's declared use. Learn records its completed courses through it once Learn's change lands.

**An employee's id from a sign-in, and nothing more.** `hr.company.find_employee` (hidden, read-only, HR Manager and
HR User, or a declared use) answers the id of a company's employee who signs in with an email, or null, so that an app
such as Learn need not read whole employee records to find one.

- A cancelled training session deletes the records it made through the record path (audited, with their deleted
  events), and the session's records carry `session:<id>` as their source.
- The upkeep closes job openings past their closing date through the record path, on the workspace's day (it used the
  database's day and wrote the table directly, so the version and audit trail missed it).
- Training records are in a person's export and erasure, kept as employment records.

## 0.17.1

Packages `hr` 0.6.2, `payroll` 0.8.2, `hr_erp` 0.5.1, `payroll_erp` 0.6.1. No behaviour or database change. Parameters the handlers already read are now declared, so the gate takes them: Post It and Posting Date on the expense claim, advance and advance-return payment entries and Post It on the full and final one; Amount, Paid From, Posting Date and Post It on the payroll bank entry; Active on Activate / Deactivate of a salary structure.

**Every action says what "done" means.** Each of the 43 HR and payroll actions carries a `contract:` (effect, completion sentence, result shape; `{type: object}` where the action answers with its record). Holding a salary names Release Salary as its undo, and recording a payment made elsewhere names Undo Payment Made Elsewhere. The bank payment file is answered once: a repeat through the gate says so and does not carry the file, so no bank account numbers stay in the receipt.

## 0.17.0

Needs Ferrum 0.4.0 (apps' upkeep runs one workspace at a time, on whichever replica is free). No database or interface change.

**Upkeep is one workspace's.** `maintenance(k, tenant)` does HR's upkeep for the one workspace the platform hands it (attendance, leave expiry and accrual, job openings, leavers, document expiry, overdue tasks); the list of workspaces is the platform's. The suites no longer run ERP's upkeep at boot: the accounting package makes the ledger's partitions itself.

## 0.16.0

Payroll and ERP 0.6.0. Needs the same platform as 0.15.2, and ERP 0.30 for the suite. No interface change.

- **A payroll run's bank file is one instruction to the bank, however often it is downloaded.** Bank Payment File
  stamped a new message id from the clock each time and kept nothing, so a file downloaded again (after the bank's
  portal timed out, say) and uploaded again paid every salary twice: banks take a message id once. Each file is now a
  round of the run under message id `<run number>-<round>`, kept on the run (Last Bank File; Bank File Rounds counts
  them, and each employee row shows the Bank File Round that pays them). Asked again, the run gives its last round's
  file unchanged, whatever format is asked. **New Round** makes a file under the next message id for whoever no
  earlier round's file pays, as ERP's supplier payment runs do; with nobody left it is refused. The action now writes,
  so it is no longer read-only.
- **What happens today is dated on the workspace's day.** A correction's posting date, the journals that take a
  corrected slip's share back and reverse a cancelled run, slip, expense claim or loan, the posting dates accruals,
  expense claims, payments and loans take when none is given, a released salary, a loan's deferral and settlement, a
  completed checklist task, an expected joining date and the reports' default days were taken from the UTC day: in
  India a correction made before 05:30 on 1 April posted on 31 March, in the year before. They take the workspace's
  day from the request now (Ferrum's `Ctx::today`), as the rest of HR already did.

Tests: the payroll scenario asks for the bank file again, in another format and for a new round; a new scenario moves
the workspace to a zone whose day is not UTC's and checks a release, a correction and the journal taking its share
back. The suite keeps files in memory.

## 0.15.2

Payroll 0.8.1. Needs the same platform as 0.15.1, and ERP 0.30 for the suite. No interface change.

- **Payroll's package has one SQL file.** `002_payroll_opening.sql` and `003_payroll_corrections.sql` are folded into
  `001_payroll_keys.sql` (the schema they make is unchanged). **Upgrading:** a development database that applied the
  old files is reset (a new database is made afresh); nothing else changes.
- The end-to-end suite looks the salary component's liability account up as "Withholding Tax Payable", the name ERP
  0.30 gives the chart account that was "TDS Payable".

## 0.15.1

Needs the same platform as 0.15.0. No database change. Interface only, `ui/dist` rebuilt with Ferrum-Frontend `06bd1a2`.

- Whether the next check-in is in or out, and how long a request has waited, are counted on the workspace's clock (or
  the person's own); they were the browser's. "today" and "yesterday" are in the page's language.
- The two routes to the screens apps no longer have (`apps/:app/settings`, `x/:app/:page`) are gone.
- The page starts through the frontend's `mountApp`; the
  interface lint has no baseline file any more.

## 0.15.0

Payroll 0.8.0, Payroll and ERP 0.5.0. Needs the same platform as 0.14.2. No interface change. The packages' SQL reads
as their final schema, and a database is made afresh.

- **No upgrade history in the package SQL.** `payroll_erp/001_salary_payments.sql` shared out the bank entries made
  before 0.10.0, which paid a run as a whole, over its slips. Every bank entry Payroll makes records what it pays each
  slip, so the file is gone, and Payroll and ERP has no SQL of its own.
- **One definition of a slip's period.** `payroll/001_payroll_keys.sql` makes the constraint that keeps one regular
  slip per employee and period, with off-cycle slips beside it; `003_payroll_corrections.sql` no longer drops and
  makes it again, and only makes the table of what each slip was paid.

Tests: the end-to-end suite no longer runs that file over a paid run, nor the scenario of a run paid in part twice the
old way; a payroll bank entry for less than what is due is still refused.

## 0.14.2

A salary is paid once, however its payments meet. No package changes.

- **Two payments that list the same salary at the same moment pay it once.** A salary carried into later runs (a
  correction, or one held and released) is listed by the bank entry of every run that lists its employee, and by its
  own run's payment recorded elsewhere or a leaver's statement. Each read what was still owed without holding the slip,
  so two of them submitted at the same moment both paid it: a bank entry beside a payment recorded elsewhere at any
  time, or two bank entries numbered from different series (dated in two fiscal years, say; entries of one series
  waited for each other's number first). The slip even showed it paid once, since the second wrote its total over the
  first's. Now the slip is held while what was paid of it is added up, and a payment that would take it past what it
  owes is refused (salary slip … was settled meanwhile; try again): made again, a bank entry pays what is still due.
- **Upgrading.** Nothing to do.

## 0.14.1

HR 0.6.1. Nothing a server keeps in its memory decides what leave accrual does.

- **Leave accrual runs once a day, whichever server runs the upkeep.** Each server remembered in its own memory which
  policies it had accrued that day, so every server that took a turn at the upkeep (and every restart) did the day's
  work again: it changed nothing, since what was granted is counted first, but it was the whole work each time. The
  policy now records the day and how many active employees had it (`accrued_on`, `accrued_people`, hidden), every
  server reads that, and the run takes it with an update only one run can win, in the transaction that grants the
  leaves: of two runs at the same moment the second waits, then finds it done. A run that fails is undone with its
  record and tried again on the next round. Someone given the policy or taken off it still runs it again that day.
- **Upgrading.** Nothing to do: the first upkeep after the upgrade accrues each policy once more, which grants nothing
  new, and records it. A server of the release before, still running during the upgrade, keeps its own memory as it
  did.

## 0.14.0

HR 0.6.0. Approvals a workspace had to add by hand now ship with the package (Ferrum's package approval policies).

- **A job requisition asks before it is submitted**: the hiring manager's manager when the request names a hiring manager (new field) whose manager has a sign-in (Approving Manager is worked out when it is saved), otherwise an HR Manager; the requester never approves their own. Approval opens the job as before.
- **A job offer asks before it is submitted**: an HR Manager and, by salary band, the people Recruitment Settings (new, HR Manager) names: an offer whose CTC is above Band 1 (Band 2) also asks that person. With the bands empty, which is how it ships, one HR Manager step.
- **Upgrading**: a workspace that already set its own approval on either document keeps it; one that set none now has the package's, which it can switch off or replace in Studio like any customization. Requisitions and offers waiting to be submitted ask on their next submit.

## 0.13.0

Letters, certificates, the payslip and payroll files as document templates a workspace edits (Ferrum's document and message templates). HR 0.5.0, payroll 0.7.0. Nothing names a country; an upgraded workspace keeps working as before with no administrator action (a letter's document type and its numbering series are made the first time the button is pressed).

- **Letters and certificates.** Document templates `hr.offer_letter`, `hr.appointment_letter`, `hr.employment_certificate`, `hr.warning_letter`, `hr.relieving_letter` and `payroll.salary_certificate`, each a page with plain wording that names no country, law or authority; amounts in figures and words in the document's language and the company's currency; the letterhead read from the company the way ERP's print layouts read it (without ERP the company's name and country). One button each: Issue Offer Letter (on a submitted job offer), Issue Appointment Letter, Issue Employment Certificate and Issue Warning Letter (on the employee, the warning asks what it is about), Issue Relieving Letter (on a submitted separation), Issue Salary Certificate (on a submitted salary structure assignment). Who may press them is by role: HR managers and HR users, the salary certificate HR managers and payroll managers. A button numbers the letter in a series for its type (the Employee Document Type's Letter Number Prefix, `APT-2026-27-0001`; one series per type and financial year, gapless, so nothing is issued twice or skipped), writes the Letter register entry, keeps the file on the record and files it among the employee's documents (an offer to someone who is not an employee yet is in the register only), and, when asked, mails it with the file attached through the message template `hr.letter_issued`. A type is found by its Letter Code, so renaming it, or changing its prefix or who sees it (a warning is HR only by default), changes nothing else. An employee asks HR for a letter with Request a Letter (message template `hr.letter_requested`, to the HR managers).
- **The payslip as a document template.** `payroll.payslip` has the print format's content. It is not the salary slip's default, so a print goes on using the print format, a workspace's customised one included, until a workspace makes the template its own default (save a copy of it with Default ticked); then the same page prints, mails and is edited as one. Send Payslip on a submitted slip keeps the file on the slip, files it once among the employee's documents (pressing it again replaces the file) and mails it through `payroll.payslip_mail`; a file that leaves shows the tax id, account number and IBAN by their last four digits only.
- **Files from a payroll run or a period.** A document template about a saved report over slips (Studio's `query:`) is a file or a page: text, CSV or XML, one row per employee, any employee field (a workspace's own included) a column of the report, totals and counts computed in the template; made on demand by those who may export, on the audit trail as an export, the same file made again, the report's own filters and dates choosing the run or the period. Two generic examples with a made-up layout and an annual statement per employee, mailed to each, are in `packs/` (two packs, installed in order).
- **Names in Arabic and Hindi** for the fields, entities, actions and options of 0.12.0 and this release.

Not done: the bank file (ISO 20022 and CSV) is still written in Rust; see the README.

## 0.12.0

What a business meets on day one around the core, and payroll rules a workspace or a country pack writes as
data. HR 0.4.0, payroll 0.6.0. Nothing names a country; an upgraded workspace keeps working as before with no
administrator action (each new job of the upkeep waits for the fields it reads).

- **Employee documents.** Document Types (category General, Identity or Bank; who sees it: HR only, Employee,
  Employee and Manager; whether employees upload it; whether it expires and how many days before to warn,
  30 by default; required for everyone or for a department, designation, employment type or branch). Employee
  Documents with the file, number, issue and expiry dates; Verify by HR (never the employee); changing what was
  verified takes the verification away. The employee sees their own of the types shown to them, their manager
  a general one whose type says so, an HR user no bank document. The upkeep warns the employee and the HR
  managers once per expiry date (message template `hr.document_expiring`, value `document_type`). Report:
  Expiring and Missing Documents.
- **Onboarding and offboarding from templates.** Checklist Templates (Onboarding or Offboarding; department,
  designation and employment type, empty for any; priority) with tasks: a role, or an employee field naming who
  does it (reports_to for the manager), due days from the joining or last working day, a document type to
  collect, required, approval. A new onboarding or separation takes the matching template and its tasks are
  copied in by the Apply Checklist action's `copy_lines`; an accepted offer's employee gets their onboarding.
  A task with a document type waits for that document; one asking approval counts once someone else approves
  it; the checklist is complete when every required task is. Assignees see their tasks in My work, may change
  only theirs, and are reminded once when one is overdue (`hr.checklist_task_overdue`).
- **Recruiting as a pipeline.** Job Requisitions open their job when submitted, after whatever approval policy
  the workspace sets on them. Recruitment Stages per job (else the defaults) in order, by category (Screening,
  Interview, Offer, Hired, Rejected): applicants start at the first, every move is kept, a Rejected stage needs a
  reason and rejects them, Hired accepts them; the employee made from an offer moves them there. A job's
  interview criteria with weights; interviewers' scorecards and a weighted score. An offer takes the approval
  a workspace sets on its submit. Openings carry an application link for a published list.
- **Payroll formulas see what statutory rules need.** `employee.<field>` and `location.<field>` (the branch,
  now with region and country), `period` (start, end, month, year, number, count, left, days), `ytd.<abbr>`,
  `ytd_total` (gross, deductions, net, employer, taxable and tax with the opening figures), `previous.<abbr>`,
  `declared.<code>` and `verified.<code>` (exemption categories now have a code; declared amounts a proof and
  Verify Proofs), and Payroll Lookup Tables with effective dates, keys and bands read by `lookup(table, 'rate' or
  'amount', value, key, key)` and `banded(table, value, key, key)`; `years_between` and `months_between`. A
  contribution capped by a ceiling that changes by year, a tax by bands on the projected year trued up to date
  less verified declarations, a levy by region and month and an exemption as the least of three are formulas.
- **Check-ins with place and proof.** A check-in carries latitude, longitude, accuracy, a photo and a device
  mark; a branch a point, a radius (200 m) and a rule for its employees' own check-ins outside it or without a
  position (Off, Warn, Refuse; a shift may say otherwise). Distance and Place are kept on the check-in.

## 0.11.3

Rebuilt with Ferrum-Frontend 9e7190c, the design system as tuned after the landed build was reviewed. The left menu's icons are chosen so that none repeats on more than three rows and each fits its row; their drawings load beside the first page instead of inside it, so the page starts lighter; a row that scrolls sideways fades at the edge where there is more, in every browser and with reduced motion; a printed record leaves out empty fields and keeps its totals with the table; menus and popovers sit inside the page's landmarks for assistive technology; a selection bar folds what does not fit into More on a narrow screen. Nothing else changes.

## 0.11.2

The interface follows the upgraded design system, rebuilt with Ferrum-Frontend 76c4fad. Text uses the kit's type roles (nothing under 12px) and controls its height tokens; loading shows skeletons shaped like what is coming; empty, no matches, denied, offline and failed are told apart; status colours come from stored state ids. The interface check now runs the UI lint against an empty baseline. A request's colour comes from its stored state, not from the wording shown.

## 0.11.1

A salary slip prints as a payslip: the company, the period, the employee, the days, earnings and deductions side by side with arrears, adjustments and loan instalments, employer contributions apart, net pay.
Draft, Cancelled, Off-cycle, Final settlement and held salaries are marked on it. Payroll 0.5.1; nothing else changes.

## 0.11.0

For a company moving its payroll here with its loans and its late leave.

- **Additional salary that repeats.** Repeats, with Until (empty: until stopped) and Every
  (Periods): paid once in every regular slip in range, or every N-th. Stop or Change stops it from
  the next period not yet paid, or carries it on there at a new amount (a new additional salary
  keeping its cycle). A correction of a paid period still pays it at that period's amount; its tax
  tick applies to each payment. Refused: one that repeats off-cycle, cancelling one a slip paid.
- **Leave and attendance changed after the payroll ran.** A change by a person that alters what a
  submitted regular slip paid (leave without pay approved or cancelled, an absence marked or removed,
  a half day, an attendance request) is refused, naming the slip and the days, until someone who
  submits slips chooses on that slip (Changes After Payroll): Carry to Next Pay, or Correct the
  Slip. A change that alters nothing paid goes through. Carried, the next slip (or an off-cycle one)
  has a Pay Adjustment: the period, the days, its day's pay as paid, the amount and the reason, part
  of gross pay and posted to the salary expense account, carried once; a correction of the period
  pays its days as they are and takes back what was carried. Slips show what still waits (Changed
  Since Submitted, a filter); a leaver's last slip carries all of it.
- **Employee loans** (with the connector to ERP). Paid from the bank on their day (Employee Loans
  debited), repaid from the first month over a number of months or an amount a month, interest on
  the balance left at a yearly rate (none by default). Each monthly slip deducts the instalment due,
  principal and interest apart (the loan and Interest on Employee Loans credited), never more than
  the pay allows: the rest is due with the next. Defer an Instalment (with a reason), Repay Outside
  Salary (in part, or all of it: paid off), Write Off (to an account, with a reason). A slip
  corrected or cancelled gives its instalment back. The schedule shows what was deducted, deferred
  and is due; the balance is what the loan account holds. A leaver's balance is a recovery on the
  full and final statement and is closed by its entry. Refused: an amount a month below the first
  month's interest, cancelling a loan repaid in part, deferring a month already deducted.

What an upgrading workspace sees: each slip already submitted has no choice made, so a change to a
paid month is refused until one is made on its slip. The Employee Loans and Interest on Employee
Loans accounts are made on the company when the first loan needs them (or Create HR and Payroll
Accounts); set others on the company if the chart has its own. Additional salary already made is
one-off, as before. Names of the new models, fields and actions in Arabic and Hindi (translated by
the model, to be reviewed by native speakers).

Not yet: a list of what is waiting beyond the slip list's filter; an employee advance recovered
through salary; loans in My space; a loan topped up; loans repaid weekly or fortnightly (monthly
only); an instalment taken by an off-cycle slip.

## 0.10.0

For a company moving its payroll here with nothing to put right by hand.

- **One person's pay corrected after the run is posted.** A slip of a payroll entry whose slips are
  submitted has Correct: the slip is cancelled with its share of the run's accrual taken back (an
  entry of its own, today), and a draft for the same period is made in its place, for the person to
  put right (attendance, leave, additional salary of that period) and submit. Submitted, it posts its
  own accrual, by the employee's cost centre as the run's, with its employer contributions; the
  cancelled slip stays, Replaced By the correction, which Replaces it, and the run's row shows the
  correction. Nobody else's slip or posting is touched. When the run was already paid, nothing sent
  to the bank is undone: the correction takes over what the bank paid of the slip it replaces, so a
  higher one leaves the difference owed (paid with the next bank payment that lists the employee, or
  an off-cycle one) and a lower one leaves an excess, taken back from their next slip of a payroll
  run as Excess Pay Recovered, never more than that pay; what it cannot take is shown as Still to
  Recover and taken from later pay. The payroll payable account holds what the slips still owe at
  every step. Later slips' income tax counts the corrected slip, not the cancelled one. Refused:
  cancelling such a slip directly (Correct it, or cancel the payroll entry), correcting a slip
  already corrected.
- **Arrears.** When a salary assignment takes effect in periods already paid (a revision entered
  late), the employee's next slip works each such period out again as it was paid (its working and
  payment days, leave without pay, absences and proration, every component that depends on another),
  with the assignment in force now, and pays each component's difference as arrears; a lower one is
  taken back the same way. The breakdown is kept on the slip (Arrears: period, component, as paid,
  due now) and each component's total is in its row (Arrears). Arrears are worked out from what is
  submitted every time a slip is saved, so the same revision and period never pay twice, a slip made
  again carries them once, a period corrected after its arrears were paid counts what was paid, and
  a revision withdrawn before anything paid it leaves nothing behind. Refused: withdrawing an
  assignment a submitted slip's arrears were worked out from.
- **Income tax.** Arrears raise the year's projected tax as additional salary does, spread over the
  periods left as before. An additional salary can have its full tax deducted in the period it is
  paid instead (Deduct its full tax in the period it is paid, off by default); an off-cycle slip
  always deducts the full tax of what it pays, as no later period counts on it. A leaver's last
  slip settles the year as before. The year's tax is the same, to the cent, as when the same pay is
  given without a correction or a backdate.
- **Off-cycle pay.** A payroll entry or a salary slip can be Off-Cycle: for one day (its start date)
  and, for a run, the employees listed. Its slips pay only Additional Salary marked Off-Cycle with
  that payroll date, and arrears, with the tax they bring; never the period's regular pay, which an
  off-cycle slip does not count twice and does not stand in the way of. Get Employees lists those
  with an off-cycle additional salary on the day or something still owed from a corrected or
  released slip, or arrears due; others can be added by hand. They post, pay and appear in the bank file and salary register
  as any slip does, and later slips' tax counts them. Refused: a second off-cycle slip for the same
  employee and day; an off-cycle additional salary whose day an off-cycle slip already paid.
- **Held salaries.** A slip of a payroll run can be held (Hold Salary, with a reason) until it is
  paid: it is computed and accrued as everyone's, shown as held on the slip and the run's row, and
  left out of the bank entry, the bank file and the bank remittance report. Release Salary pays it
  with the next bank payment that lists the employee (the next run's, an off-cycle one, or its own
  run's again), and a full and final statement pays it (and anything else still owed or paid too much
  on their run slips) on a line of its own (Payroll Salary), held or not. A run is Paid once every
  slip of it is.
- **A run paid outside Ferrum** (by the company's own journal entry, or matched on the bank
  statement) has Record Payment Made Elsewhere (a date and a reference): each of its slips not yet
  paid and not held counts as paid by that reference, nothing is posted (the company's own entry
  is), and the run shows it and is Paid. A correction after it pays or recovers only the difference.
  Undo Payment Made Elsewhere takes it back while no correction counts what it paid. Refused: Make
  Bank Entry for what was recorded as paid elsewhere (it says so), and cancelling the run before the
  record is undone.
- **The bank entry and the bank file pay the same**: each salary of the run in full, with what is
  still owed on the employee's corrected or released slips of other runs, one transfer each. What a
  bank entry pays each slip is kept (Paid Amount on the slip). Refused: a payroll bank entry for
  another amount than what is due, and submitting one made before what is due changed (make it again).

Data already there: a payroll entry's bank entries made before are shared out over its slips in
the order the bank file lists them, once, on upgrade (payroll_erp/sql/001), so their slips are paid
and a run paid in part has its first slips paid. Slips' arrears tables start empty and their rows'
Arrears at nothing. Salary slips made by hand outside a payroll entry, and a statement's own slip,
are paid as before, outside these payments. Additional salary keeps its tax spread as before
(Deduct its full tax… starts off). Make Bank Entry stays on a run once it is paid and says there is
nothing left to pay. Names of the new model, fields, actions and option in Arabic and Hindi (46 each
in ui/src/locales/names, translated by the model, to be reviewed by native speakers).

An upgrading workspace that pays salaries outside Ferrum records each run already paid that way
(Record Payment Made Elsewhere) before correcting any of its slips: until then Ferrum counts them
unpaid, and a correction would pay the whole corrected slip.

Not yet: a revision that takes effect within a period counts for the whole of it, as a slip made now
for that period would (no split by days); arrears for a component additional salary replaced in a
period are not worked out.

## 0.9.0

For a company moving its HR and payroll here, and its leavers.

- **Employer contributions.** A salary component can be an Employer Contribution (the employer's
  share of provident fund, insurance or social security), in a salary structure's third table,
  Employer Contributions. It is computed like any other component, after the deductions (formula,
  condition, order, proration; a wage ceiling is written in the formula, as
  `min(BS * payment_days / working_days, 15000) * 0.12` for India's provident fund on the basic
  earned), and is never part of gross or net pay: the slip shows it in its own section and its
  Total Employer Contribution, and the salary register and payroll summary in their own columns
  after the deductions. A run posts it with the accrual: the cost debited (the component's expense
  account for the company, else the default salary expense account, by the employee's cost
  centre, as earnings are) and the liability it is owed on credited; cancelling the run reverses
  it. Refused: a contribution in the earnings or deductions (or an earning in the contributions),
  and a run whose contribution has no account for the company.
- **Opening Payroll Figures.** Per employee and payroll year: the taxable earnings and income tax of
  the time before the first slip made here (what the system you moved from paid), and a previous
  employer's taxable income and tax in that year. Income tax on every later slip counts them, so a
  company that moves here mid-year deducts what the year's tax calls for, and a joiner is taxed on
  the year's whole income with credit for the tax already paid. They can be imported like other
  records (Payroll Manager). Refused: figures reaching into months a slip submitted here already
  pays, a second set for the same year, a day outside the payroll year, and a slip starting on or
  before their last day (so nothing counts twice). The Income Tax Deductions report shows them on
  columns of their own (taxable income and tax before here, a previous employer's income and tax)
  and adds them into each employee's Year's Taxable Income and Year's Income Tax, which for a payroll
  year are what the last slip's income tax counted; an employee with opening figures and no slip in
  the period is listed too.
- **A leaver's tax.** The slip of the period an employee leaves in (their relieving date within it)
  settles the year: the tax on what the year actually paid them, less what was deducted, instead of
  spreading the year's projection over months they will not work. The slip says so (Final
  Settlement).
- **Notice.** A separation carries the day notice was given (Notice Given On, which was the
  resignation letter date), the notice due (the employee's new Notice Period, else the company's;
  none on a death, retirement or contract end) and the Last Working Day (which was the relieving
  date), and works out the notice served and short. Death is a reason. Submitted, the employee stays
  at work until the last working day: still Active, paid (the last month prorated to the day),
  accruing leave, on the calendars and in the directory, which shows those who see every employee
  that they are serving notice and until when. The upkeep makes them Left once the day has passed,
  and then ends their sign-in (it was ended on the day itself); a day already past makes them Left at
  once. Withdrawn (cancelled), the separation puts them back, unless a submitted full and final
  statement settles it. Notice short is recovered from the employee (the default when they resign),
  paid in lieu (the default when the employer ends it) or waived.
- **The full and final statement gathers it all.** Get Outstanding Amounts now adds, before the
  claims and advances it gathered: the pay earned up to the last working day that no slip covers yet
  (a salary slip of its own for that pay period, which settles the year's tax; it is submitted with
  the statement, posting its accrual, and paid by it from payroll payable); each encashable leave
  type's balance left that day (at the structure's encashment amount a day, else a day's pay, used
  up from the balance when the statement is submitted and given back when it is cancelled); notice
  recovery or notice pay at a day's pay (the last slip's full gross over its working days); and
  gratuity by the company's rule. Each gathered line keeps what was gathered (Gathered) beside the
  amount, which a person may change with a Reason; gathering again keeps their change. Refused: a
  changed amount without a reason, a last-pay line that is not its slip's net pay (change the slip
  with an additional salary and gather again), more leave than is left, and a pay period before the
  last working day that no slip pays.
- **Gratuity**, on the company (with the connector to ERP): Gratuity After (Years), Gratuity Days per
  Year, Gratuity Days in a Month, Gratuity Pay (a formula over the last slip's components, gross when
  empty) and Gratuity Part Years (more than six months counting as a year, completed years only, or
  pro rata). No country's rule is built in: India's 15 days' pay a year on a 26-day month after five
  years is 5, 15, 26, `BS` (with DA where paid) and the first rounding. A death waives the minimum.
- **Where things are.** The full and final statement is in HR beside Employee Separation and in
  Payroll (no longer under Expense Claims); Leave Encashment is under Attendance & Leave; Opening
  Payroll Figures under Payroll. Their routes and permissions are as they were. My space links the
  person's payslips to their tax exemption declarations.

Data already there: components keep their types and slips their rows (Employer Contributions starts
empty). Employees an earlier release made Left on submitting a separation whose last working day has
not passed are put back to Active by a backfill (`serving_notice`, at the hourly upkeep), and become
Left after it; a separation made before has no notice figures until it is saved again. A statement
made before has no gathered amounts, so its lines need no reason. Names of the new models and fields
in Arabic and Hindi (855 each in ui/src/locales/names, translated by the model, to be reviewed by
native speakers); rebuilt with Ferrum-Frontend 56e3e0b.

An upgrading workspace sets: the company's Notice Period (Days) (and an employee's own where it
differs), its gratuity rule (none is paid until Gratuity Days per Year is set), and for each
employer contribution component an account for each company.

Not yet: a leave allocation granted for the whole year is not prorated when someone leaves part-way;
tax on leave encashment and gratuity paid through the statement (they are not on a slip, so not
taxed; India exempts both within limits).

## 0.8.14

The reports it defines in code (their titles and parameters) have names in Arabic and Hindi too, with its models' and manifest's (797 each in ui/src/locales/names). Translated by the model, to be reviewed by native speakers.

## 0.8.13

Rebuilt with Ferrum-Frontend 43d7779: the names of its models, fields and manifest in Arabic and Hindi (795 each in ui/src/locales/names, which the platform serves to every page of the workspace, so a record's labels, the launcher and the bar read in the person's language), and the sentences its pages still showed in English (split around a link or a figure, built in code from a template or word by word) whole and translated (263 words each in ui/src/locales). Translated by the model, to be reviewed by native speakers.

## 0.8.12

Rebuilt with Ferrum-Frontend 046a3a2: the sentences its pages built in code (counts, dates, what a toast or a screen reader says) go through t() too, as whole sentences where code chose a word, and carry built-in Arabic and Hindi (233 words each in ui/src/locales, translated by the model and to be reviewed by native speakers).

## 0.8.11

The assistant knows what its records mean in its pages (contributes.shell.assistant): their states, what counts and where figures come from, with questions it suggests asking there. Personal and health details are in field groups: Employee.date_of_birth (personal), Employee.blood_group (personal), EmployeePromotion.revised_ctc (pay), JobOffer.ctc (pay). Every role that read or wrote them is granted the group, so people see what they saw, and an AI provider gets them only where the workspace's egress policy allows the group.

Its reports keep to the workspace's egress policy too (FERRUM-AI-003): run for an AI provider the workspace has not allowed them, upcoming events leave birthdays out, and the income tax and bank reports, which read salary slips and bank details, are refused. Two tests expected the platform's old word for a duplicate and now read its message, which names the fields ("another Job Applicant already has this Email Id and Job Opening").

## 0.8.10

Rebuilt with Ferrum-Frontend 389b2af: its own words carry built-in Arabic and Hindi (207 words each, ui/src/locales, translated by the model and to be reviewed by native speakers), fetched for the page's language only. The labels it keeps in objects, its dialogs, its page titles and the words it keeps in variables go through t() as well, and the names and sizes it shows as they are keep their order right to left. Its pages are drawn once their words are in, and its entry carries only the parts of the kit it uses.

## 0.8.9

Rebuilt with Ferrum-Frontend 1f5981d: an action's link, code or token shown once is kept in a dialog to copy, and on a page that reads right to left, English left untranslated keeps its own order. Its own words go through the kit's t() (169 places), so a workspace's own words for its language reach them, and Admin, Interface words lists them under it (dist/words.json).

## 0.8.8

Rebuilt with Ferrum-Frontend 8a1c2e7: a workspace's own words for its interface (Admin, Interface words) reach its pages as they load; an attachment field that holds a picture shows it; and a value another record already has is said so, where the form said the record had been changed by someone else. Its own screens' margins, paddings, borders, alignment and insets go by the line's start and end, so they mirror right to left as the kit's do; what it places by coordinates (boards, timelines, charts, handles) stays as it was.

## 0.8.7

Rebuilt with Ferrum-Frontend 9d80f4f: right to left, its pages mirror as they read (icons that point along the line, margins and alignment by the line's start and end, arrow keys along it), and the records pages' words are in Arabic and Hindi.

## 0.8.6

Rebuilt with Ferrum-Frontend 204b713: a new record's box whose default is 1 shows ticked, as it is saved.

## 0.8.5

Rebuilt with Ferrum-Frontend 6cfda39: an action's dialog says every refusal, the errors on what the action made (another record's rows) among them, and an action with parameters and a confirmation asks once.

## 0.8.4

Rebuilt with Ferrum-Frontend b39fffb: its pages show times on a person's own clock when they chose one on their Account page, while today and due dates stay on the workspace's day.

## 0.8.3

Your last check-in or out is on the workspace's clock. Rebuilt with Ferrum-Frontend d350579, so its records' pages show times on the workspace's clock too, a draft numbered on submit is headed as a draft, and a record of an app that is not installed says so.

## 0.8.2

Rebuilt with Ferrum-Frontend 20d08e5: a record page reads an empty number or check as the server does, so an action whose condition needs one shows, and a workspace's settings open as their one record.

## 0.8.1

The actions ask for what they read. None declared its parameters, so a page could never give them: Allocate Leaves, which needs the period's dates, could not work from one, and Add Weekly Offs could not without the list's weekly off. They now declare them: Allocate Leaves its dates, company and carry forward, Grant Accrued Leaves its date, Add Weekly Offs its weekday, Mark Attendance Up To Date its last day, Create Employee the date of joining and the member who signs in as them, and the payments of claims and advances (and an advance's return) their amount and bank account (hr-erp connector 0.2.1). Carry forward takes the page's Yes as well as true. A new advance starts with 0 paid, claimed and returned rather than nothing, so its page offers Make Payment Entry: its condition (`paid_amount < advance_amount`) held on the server, which reads an empty number as 0, but not on the page (found walking hire to retire). Create Employee opens the new employee and says who joins when; a claim's or an advance's Make Payment Entry says the draft journal entry waits for accounts in ERP.

## 0.8.0

A leaver's full and final statement (hr-erp connector 0.2.0, package hr_erp 0.2.0): a submitted separation's Create Full and Final Statement makes it with what is open each way, their approved expense claims not yet paid and their paid advances not yet claimed or returned, and gratuity, notice pay or a recovery can be added by hand. Submitted, its Make Payment Entry makes one journal entry that debits what is paid, credits what is recovered and pays the difference from the bank (or takes it in); submitting the entry pays each claim and returns each advance the statement names and marks it paid, and cancelling the entry undoes all of it. One statement per separation; a paid statement is not cancelled before its entry. Expense claims, advances and statements are now declared as personal data kept as accounting records. Rebuilt with Ferrum-Frontend 22d49b9: a settings page is headed by what it is.

## 0.7.4

Rebuilt with Ferrum-Frontend ae13c69: in a workflow state that names what may change, the other fields show read-only, and the fields the state needs show required.

## 0.7.3

Personal-data requests find employee, job applicant records by the person's phone number as well as their email, and list the employee, job applicant records holding their name apart, for an administrator to judge (never erased for the name alone) (Ferrum's FERRUM-PRIVACY-002). Bank account numbers, IBANs, tax and national ID and passport numbers are left out of every list export, whoever exports (FERRUM-IDENTITY-012).

## 0.7.2

Rebuilt with Ferrum-Frontend daeadda: after an action runs, a record page shows what the action said it did rather than only that it is done.

## 0.7.1

- Employees' bank account numbers, IBANs, tax IDs and national IDs show their last four
  characters, and passport numbers that there is one, to those who may not read bank or identity
  details (FERRUM-IDENTITY-012): HR users see "•••• 3344" where they saw nothing. Lists and filters
  keep to what each person may read, as before.
- Interface rebuilt with Ferrum-Frontend f62c200: an action says what it did ("2 payments of
  173247.14 INR in all") rather than "done".

## 0.7.0

A payroll run's **Bank Payment File** (FERRUM-HR-002): the file a bank pays the run from.

- ISO 20022's customer credit transfer initiation, `pain.001.001.09`, with the category purpose
  `SALA`: one payment information block from the company's account, one transaction per employee
  paid by bank, each with its salary slip as the end-to-end reference. An employee with an IBAN is
  paid to it; one without is paid to their account number at the bank their routing code names,
  in the clearing system of the company's country (IFSC in India, ABA in the United States, sort
  codes in the United Kingdom and so on). Euros between IBANs go by SEPA's service level.
- Or a CSV for a bank's bulk-upload sheet: name, account number, IBAN, routing code, bank, amount,
  currency, the day and the reference.
- The company's account is Finance's Bank Account for the account salaries are paid from (the
  run's, else the company's default bank account), or the IBAN or account number given with the
  request where Finance is not installed.
- Read with the caller's own rights: refused to anyone who may not read employees' bank details or,
  from Finance, the company's own; refused, naming them, while anyone paid by bank has no account
  to pay into. Employees paid in cash or by cheque are left out, as is a slip with nothing to pay.

Not yet: validated against the published schema or a bank's own validator (the elements follow
pain.001.001.09's order; banks each add rules of their own), and bank-specific CSV layouts.

## 0.6.1

Rebuilt with Ferrum-Frontend 89b7cc7: a field's label names its control for assistive technology, and a record whose title is a link shows that record's title, not its id.

## 0.6.0

Income tax as a jurisdiction sets it, beyond progressive slabs.

- An Income Tax Slab takes a rebate: up to its most, while the taxable income is at most its
  limit (India's section 87A: up to 60,000 while it is at most 12 lakh).
- And other taxes and charges: each a percent of the tax so far, where the taxable income is
  within its bounds, in their order, so a surcharge comes before the cess on tax and surcharge.
- `tests/fixtures/india-new-regime-fy2025-26.json` holds India's new regime for FY 2025-26 as the
  Income Tax Department's page prints it, read on 4 November 2026, with the tax at nine incomes
  worked from the page rather than from the code; a unit test checks the engine against it.
  Marginal relief just above the rebate's limit and the surcharge are not in it: the page does not
  state the first, and the second was not read.

## 0.5.1

Hire to retire, to the end (FERRUM-JOURNEY-003).

- An Employee Separation is submitted now. Submitting it needs its relieving date and makes the
  employee one who leaves on it (status Left, that relieving date); cancelling it makes them Active
  again. HR managers submit and cancel separations.
- On the relieving date, in the workspace's time zone, HR's upkeep ends the leaver's sign-in through
  Ferrum's deprovisioning: they cannot sign in again, their sessions, keys and grants end, and what
  they were named on moves to the user of the employee they reported to. It happens once; a refusal
  (the workspace's last administrator) is logged and tried again. Signing them in again later is an
  administrator's.

## 0.5.0

- Approvals: the leave, attendance and expense requests routed to you wait on one page (the second tab of People), the oldest first. Each shows why it was asked for and what a decision needs beside it: what the leave leaves in the balance and who else in the team is away then; what the days hold now and the punches on them; what was claimed and what is sanctioned, which you can lower line by line. Approve in one click, or reject with a note that goes to the request's discussion; tick several to approve them together; J, K, A and R work from the keyboard. A card leaves at once and comes back, with the server's reason, if it is refused. The same requests are in Home's My work.
- My space (the first tab, and People's home): checking in; your leave as meters (spent, waiting for approval, left); your next time off and the holidays; your leave requests, attendance requests and expense claims in one list; the month's attendance, one disc to a day, with a way to ask for a day to be put right; your payslips; the documents on your record and the training you have passed and until when. It is one column on a phone.
- Team calendar: who is away, by week or month, with public holidays and weekly offs, for your own team (you, your manager, those under them and your own reports) or, for those who see every employee, everyone. Leave types and requests not yet decided are shown only to those who read all leave.
- People: a directory to search and an org chart to open a level at a time (a loop of managers is cut, not drawn twice), with the keyboard walking it as a tree. Phone numbers, the month's joiners and the anniversaries are for those who see every employee; HR also finds the address of the careers page there.
- Careers: a page anyone can open without signing in, at /people/careers/{workspace}: the openings that are published, open and not past their closing date, and an application form (name, email, phone, a link to a CV, a few words). The same address applies to an opening once; a form filled in by a program is thanked and forgotten. Files cannot be uploaded from the public page.
- Attendance requests: an employee asks for a missed check-in to be put right, or for days at home or on duty (up to 31 days, times for a single day). The approver (the employee's leave approver, else their manager) decides through a workflow of its own; approval marks each working day in place of what it had, and cancelling takes the marks off. Days of approved leave, holidays, days to come and days already asked about are refused. Approvers and employees are told, as with leave.
- Leave accrual: a line of a leave policy can grant a share each month, quarter or half-year instead of all at once. Employees name the policy they have, a policy says in which month its leave year starts, and every day the upkeep opens the year's allocation and tops it up to what has accrued, counting what the ledger holds first, so that running it again changes nothing. An allocation made by hand is left alone. Grant Accrued Leaves on the policy does the same on demand.
- Upkeep for one workspace is a function of its own (`upkeep`).

## 0.4.0

- Training: programs, sessions, and what each person has passed and until when.
- Personal data: a person's request now exports their salary slips, tax declarations and leave encashments, and says why they are kept: they are payroll and tax records.
- Personal data: a person's request now reaches job offers, which an erasure blanks, and exports attendance, leave, movements and appraisals, saying why they are kept: they are employment records.

## 0.3.4

- The interface starts faster: its first download holds the frame and the app's own pages, and
  lists, forms, reports and other apps' screens load when first opened (Ferrum
  docs/plan/apps-ui.md §12.9). The build keeps it within the size budget.

## 0.3.3

- Record cards (the bar's previews on hover, Ferrum apps-ui.md U5) stay off your leave requests, the requests waiting for your approval and the directory, whose rows
  already show what a card would.

## 0.3.2

- Rebuilt with Ferrum-Frontend db924b9: under the platform's bar the records frame no longer shows
  a second bell (the bar has notifications).

## 0.3.1

- Its notifications have kinds each person chooses for (Ferrum's bell, apps-ui.md U5): leave
  requests and expense claims waiting for your approval, and decisions on yours, in the bar and by
  email unless chosen otherwise. Requires the platform with notification kinds (Ferrum d22938f).

## 0.3.0

- People, an interface of its own at /people/ (Ferrum docs/plan/apps-ui.md U5), in `ui/` (built with
  Ferrum-Frontend's packages, `dist` committed and embedded as `UI`). Its home: for the signed-in
  employee, check in and out, leave balances, their leave requests and "Ask for leave"; the leave
  requests waiting for their approval, approved or rejected in place; and, for those who see
  everyone, who is away today, who joined this month, the work anniversaries of the next two
  weeks, and the directory with search. Kept current by live updates. HR's and payroll's other
  records are lists and forms in the records frame with their modules.
- Launcher entry for HR Managers and Users, Employees, Leave Approvers and Payroll Managers; Leave
  request in the Create menu; /open of HR's, payroll's and the hr-erp connector's records.

## 0.2.1

- Reading projects (for expense claims) comes with `hr_erp`, where the platform's shared
  Project is within reach.

## 0.2.0

- HR and payroll work without ERP: `hr` depends on the platform's core and `payroll` on `hr`
  (Ferrum docs/plan/apps-ui.md §13). Payroll runs compute and submit salary slips; they post to
  the ledger where ERP is.
- The connector app `hr-erp` (connectors/erp/app.yaml, shipped with HR, requiring HR and ERP)
  brings what needs ERP: expense claims and employee advances (package `hr_erp`, moved whole from
  `hr`, with their workflow, menu and roles) and payroll's accounts, cost centers, accrual journals
  and bank entries (package `payroll_erp`). Fields keep their names and columns. Requires the
  platform 0.3.2.
- Declares where it keeps people's personal data, so Administration → Personal data exports and
  erases it for a person (by email).

## 0.1.0

- First release as a standalone Ferrum app (previously part of the Ferrum repository).
