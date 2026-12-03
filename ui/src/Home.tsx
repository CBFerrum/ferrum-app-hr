// A person's own space, People's home: checking in, what is left of their leave, what is coming up
// (their time off and the holidays), their requests of every kind in one list, the month's
// attendance, their payslips and their documents. Everything is theirs: it reads what their own
// rights reach. On a phone it is one column in the order a day goes. A manager sees, first, how many
// requests wait for them.

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { lazy, Suspense, useCallback, useEffect, useMemo, useState } from "react";
import { Link } from "react-router";
import { api, ApiError, cacheName, errorMessage, formatDateTime, offlineEnv, outbox, todayIso, t, isolate } from "@ferrum/client";
import { Button, FormSkeleton, ListSkeleton, Spinner, StatePanel, StatusBadge, toast, useLiveEntity, useShellTitle } from "@ferrum/kit";
import { useMe } from "@ferrum/records";
import type { Holiday } from "./calendar";
import { f, rows, title, useCanRead } from "./data";
import { addDays, span } from "./dates";
import { Failed, Nav, useInbox } from "./Nav";
import { checkinStep, days, nextLogType, type Checkin, type Employee, type Position } from "./people";
import { type BalanceRow, comingUp, meter, requests, type Time, when } from "./space";

const Month = lazy(() => import("./Month").then((m) => ({ default: m.Month })));
const Pay = lazy(() => import("./Pay").then((m) => ({ default: m.Pay })));
const Fix = lazy(() => import("./Fix").then((m) => ({ default: m.Fix })));

/** What the server sent last of `name`, kept on this device under the workspace's offline lease (nothing when it forbids). */
function remember<T>(name: string, value: T): T {
  const key = cacheName(offlineEnv(), "hr", name);
  try {
    if (key) localStorage.setItem(key, JSON.stringify(value));
  } catch {
    // A device that keeps nothing still shows what the server sends.
  }
  return value;
}

/** The kept copy, when the server cannot be reached; the error otherwise. */
function recall<T>(name: string, err: unknown): T {
  const key = cacheName(offlineEnv(), "hr", name);
  const offline = !(err instanceof ApiError) || err.status === 0;
  try {
    const kept = offline && key ? localStorage.getItem(key) : null;
    if (kept !== null) return JSON.parse(kept) as T;
  } catch {
    // Unreadable: the error stands.
  }
  throw err;
}

/** The signed-in person's employee record, if there is one; the kept one without a connection. */
function useMine(email: string | undefined) {
  return useQuery({
    queryKey: ["people", "me", email],
    enabled: !!email,
    queryFn: ({ signal }) =>
      rows<Employee>("Employee", { filters: f([["user", "=", email]]), limit: 1, fields: "employee_name,department,designation,date_of_joining,user" }, signal)
        .then((r) => remember("me", r.rows[0] ?? null))
        .catch((e) => recall<Employee | null>("me", e)),
  });
}

/** Where the device is now, if it says within ten seconds; nothing when it cannot or the person declined. */
function position(): Promise<Position | null> {
  if (typeof navigator === "undefined" || !navigator.geolocation) return Promise.resolve(null);
  return new Promise((done) =>
    navigator.geolocation.getCurrentPosition(
      (p) => done({ latitude: p.coords.latitude, longitude: p.coords.longitude, accuracy: p.coords.accuracy }),
      () => done(null),
      { enableHighAccuracy: true, timeout: 10_000, maximumAge: 60_000 },
    ),
  );
}

/** Checking in and out, with or without a connection: each check-in is kept on the device with the time it was made and
 *  the position taken then, and sent when the server can be reached (the server keeps it within seven days). */
function CheckIn({ employee }: { employee: Employee }) {
  const qc = useQueryClient();
  const today = todayIso();
  const box = useMemo(() => outbox("hr"), []);
  const waiting = useQuery({ queryKey: ["people", "checkin-waiting"], queryFn: () => box.list().then((l) => l.length) });
  useEffect(() => box.watch(), [box]);
  const last = useQuery({
    queryKey: ["people", "checkin", employee.id],
    queryFn: ({ signal }) =>
      rows<Checkin>("EmployeeCheckin", { filters: f([["employee", "=", employee.id]]), sort: "log_time desc", limit: 1, fields: "log_type,log_time" }, signal)
        .then((r) => remember("last-checkin", r.rows[0] ?? null))
        .catch((e) => recall<Checkin | null>("last-checkin", e)),
  });
  const [busy, setBusy] = useState(false);
  if (last.isLoading) return <Spinner small label={t("Loading your check-in")} />;
  const next = nextLogType(last.data ?? undefined, today);
  const done = next === "IN" ? t("Checked in") : t("Checked out");
  const record = async () => {
    setBusy(true);
    try {
      const at = new Date().toISOString();
      const step = checkinStep(employee.id, next, at, await position());
      if (!(await box.hold({ ...step, label: next === "IN" ? t("Check in") : t("Check out") }))) {
        // A device that cannot keep it sends it now, or says why not.
        await api.post(step.request.path, step.request.body, { idempotencyKey: crypto.randomUUID() });
        toast(done);
      } else {
        const sent = await box.send();
        const refused = sent.refused.find((r) => r.step.at === at);
        if (refused) toast(refused.reason, "error");
        else if (sent.sent.some((x) => x.at === at)) toast(done);
        else toast(t("Kept on this device: it is sent when you are back online"));
      }
      remember("last-checkin", { log_type: next, log_time: at });
      await qc.invalidateQueries({ queryKey: ["people", "checkin", employee.id] });
      await qc.invalidateQueries({ queryKey: ["people", "checkin-waiting"] });
    } catch (err) {
      toast(errorMessage(err), "error");
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="row ppl-checkin">
      <Button variant={next === "IN" ? "primary" : "default"} loading={busy} onClick={() => void record()}>
        {next === "IN" ? t("Check in") : t("Check out")}
      </Button>
      {last.data?.log_time && (
        <span className="faint">
          {last.data.log_type === "IN" ? t("Last in {at}", { at: formatDateTime(last.data.log_time) }) : t("Last out {at}", { at: formatDateTime(last.data.log_time) })}
        </span>
      )}
      {!!waiting.data && <span className="faint">{t("{n} waiting to be sent", { n: waiting.data })}</span>}
    </div>
  );
}

function Balances({ employee }: { employee: Employee }) {
  const q = useQuery({
    queryKey: ["people", "balance", employee.id],
    queryFn: ({ signal }) => api.get<{ rows: BalanceRow[] }>("/api/reports/leave_balance", { employee: employee.id }, signal).then((r) => r.rows),
  });
  if (q.error) return <Failed error={q.error} title={t("Your leave cannot be shown")} onRetry={() => void q.refetch()} />;
  if (!q.data) return <ListSkeleton rows={2} />;
  if (!q.data.length) return <p className="muted">{t("No leave is allocated to you for this period yet.")}</p>;
  return (
    <ul className="ppl-balances" data-ferrum-nocard>
      {q.data.map((b) => {
        const m = meter(b);
        return (
          <li key={b.leave_type} className="ppl-balance">
            <div className="ppl-balance-head">
              <strong className="ppl-balance-days">{isolate(days(b.available))}</strong>
              <span>{isolate(b.leave_type)}</span>
            </div>
            <div className="ppl-meter" role="img" aria-label={t("{leave_type}: {value} in all, {value2} waiting for approval, {value3} left", { leave_type: b.leave_type, value: days(b.allocated), value2: days(b.pending), value3: days(b.available) })}>
              <span data-part="spent" style={{ width: `${m.spent}%` }} />
              <span data-part="asked" style={{ width: `${m.asked}%` }} />
              <span data-part="left" style={{ width: `${m.left}%` }} />
            </div>
            <span className="faint">
              {t("of {value}", { value: days(b.allocated) })}
              {Number(b.pending) > 0 && t(" · {value} waiting for approval", { value: days(b.pending) })}
            </span>
          </li>
        );
      })}
    </ul>
  );
}

/** The next time off, and the holidays to come. */
function Coming({ employee }: { employee: Employee }) {
  const today = todayIso();
  const q = useQuery({
    queryKey: ["people", "coming", employee.id, today],
    queryFn: async ({ signal }) => {
      const [leave, cal] = await Promise.all([
        rows<Time>("LeaveApplication", { filters: f([["employee", "=", employee.id], ["to_date", ">=", today], ["docstatus", "<", 2]]), sort: "from_date asc", limit: 20, fields: "leave_type,from_date,to_date,status" }, signal),
        api.get<{ holidays: Holiday[] }>("/api/app/hr/calendar", { from: today, to: addDays(today, 60) }, signal).catch(() => ({ holidays: [] as Holiday[] })),
      ]);
      return comingUp(
        leave.rows.map((l) => ({ ...l, leave_type: title(l, "leave_type") ?? l.leave_type })),
        cal.holidays,
        today,
      );
    },
  });
  if (q.error) return <Failed error={q.error} onRetry={() => void q.refetch()} />;
  if (!q.data) return <ListSkeleton rows={3} />;
  if (!q.data.length) return <p className="muted">{t("No time off or holidays in the next two months.")}</p>;
  return (
    <ul className="ppl-coming" data-ferrum-nocard>
      {q.data.map((u) => (
        <li key={u.key} data-kind={u.kind}>
          <span className="ppl-when">{isolate(span(u.from, u.to))}</span>
          <span className="ppl-coming-what">
            {isolate(u.label)}
            {u.note && <span className="faint"> · {isolate(u.note)}</span>}
          </span>
          <span className="faint">{isolate(when(u, today))}</span>
        </li>
      ))}
    </ul>
  );
}

/** Leave, attendance requests and expense claims together. */
function Requests({ employee, onFix }: { employee: Employee; onFix: () => void }) {
  const attendance = useCanRead("AttendanceRequest");
  const claims = useCanRead("ExpenseClaim");
  const q = useQuery({
    queryKey: ["people", "requests", employee.id, attendance, claims],
    enabled: attendance !== undefined && claims !== undefined,
    queryFn: async ({ signal }) => {
      const mine = f([["employee", "=", employee.id]]);
      const [leave, asked, claimed] = await Promise.all([
        rows<{ id: string; leave_type?: string; from_date: string; to_date: string; status: string }>("LeaveApplication", { filters: mine, sort: "from_date desc", limit: 6, fields: "leave_type,from_date,to_date,status" }, signal),
        attendance
          ? rows<{ id: string; reason?: string; from_date: string; to_date: string; status: string }>("AttendanceRequest", { filters: mine, sort: "from_date desc", limit: 6, fields: "reason,from_date,to_date,status" }, signal)
          : Promise.resolve({ rows: [] }),
        claims
          ? rows<{ id: string; posting_date: string; total_claimed_amount?: string; status: string }>("ExpenseClaim", { filters: mine, sort: "posting_date desc", limit: 6, fields: "posting_date,total_claimed_amount,status" }, signal)
          : Promise.resolve({ rows: [] }),
      ]);
      return requests(
        leave.rows.map((l) => ({ ...l, leave_type: title(l, "leave_type") ?? l.leave_type })),
        asked.rows,
        claimed.rows,
      );
    },
  });
  return (
    <div className="stack ppl-tight">
      <div className="row ppl-actions">
        <Link className="btn btn-primary btn-sm" to={`/e/LeaveApplication/new?employee=${employee.id}`}>
          {t("Ask for leave")}
        </Link>
        {attendance && (
          <Button size="sm" onClick={onFix}>
            {t("Fix attendance")}
          </Button>
        )}
        {claims && (
          <Link className="btn btn-default btn-sm" to={`/e/ExpenseClaim/new?employee=${employee.id}`}>
            {t("Claim expenses")}
          </Link>
        )}
      </div>
      {q.error ? (
        <Failed error={q.error} onRetry={() => void q.refetch()} />
      ) : !q.data ? (
        <ListSkeleton rows={3} />
      ) : !q.data.length ? (
        <p className="muted">{t("You have not asked for anything yet.")}</p>
      ) : (
        <ul className="ppl-requests" data-ferrum-nocard>
          {q.data.map((r) => (
            <li key={r.key}>
              <span className="faint ppl-kind">{isolate(r.kind)}</span>
              <Link to={`/e/${r.entity}/${r.id}`}>{isolate(r.title)}</Link>
              <StatusBadge value={r.state} tones={STATE_TONES} label={isolate(r.status)} />
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function Section({ id, heading, children }: { id: string; heading: string; children: React.ReactNode }) {
  return (
    <section className="card" aria-labelledby={id}>
      <div className="card-head">
        <h2 id={id}>{isolate(heading)}</h2>
      </div>
      <div className="card-body">{children}</div>
    </section>
  );
}

/** Tone by the stored state id (leave and attendance requests: Open, Approved, Rejected, Cancelled; claims: Draft, Unpaid, Paid, Rejected, Cancelled). */
const STATE_TONES = { Open: "amber", Draft: "amber", Unpaid: "blue", Approved: "green", Paid: "green", Rejected: "red", Cancelled: "neutral" } as const;

export function PeopleHome() {
  useShellTitle(t("My space"));
  const qc = useQueryClient();
  const me = useMe().data;
  const mine = useMine(me?.user.email);
  const waiting = useInbox().data?.length ?? 0;
  const [fixing, setFixing] = useState<string | null | false>(false);
  const refresh = useCallback(() => void qc.invalidateQueries({ queryKey: ["people"] }), [qc]);
  useLiveEntity("LeaveApplication", refresh);
  useLiveEntity("AttendanceRequest", refresh);
  useLiveEntity("EmployeeCheckin", refresh);
  useLiveEntity("Attendance", refresh);

  const person = mine.data;
  const sub = person ? [title(person, "designation"), title(person, "department")].filter(Boolean).join(" · ") : "";
  return (
    <div className="ppl-page">
      <header className="ppl-head">
        <div>
          <Nav />
          <p className="page-sub">{person ? [person.employee_name, sub].filter(Boolean).join(" · ") : " "}</p>
        </div>
      </header>
      {waiting > 0 && (
        <Link className="ppl-banner" to="/approvals">
          <strong>{(waiting === 1 ? t("1 request is waiting for your decision") : t("{waiting} requests are waiting for your decision", { waiting }))}</strong>
          <span>{t("Review them")}</span>
        </Link>
      )}
      {mine.error ? (
        <Failed error={mine.error} onRetry={() => void mine.refetch()} />
      ) : mine.isLoading || !me ? (
        <ListSkeleton rows={6} />
      ) : !person ? (
        <StatePanel kind="empty" title={t("Your sign-in is not linked to an employee record")} action={<Link to="/calendar">{t("See who is away")}</Link>}>
          {t("HR can link it. Then your leave, attendance and payslips are here.")}
        </StatePanel>
      ) : (
        <div className="ppl-space">
          <div className="ppl-col">
            <Section id="ppl-today" heading={t("Today")}>
              <CheckIn employee={person} />
            </Section>
            <Section id="ppl-leave" heading={t("Your leave")}>
              <Balances employee={person} />
            </Section>
            <Section id="ppl-coming" heading={t("Coming up")}>
              <Coming employee={person} />
            </Section>
            <Section id="ppl-requests" heading={t("Your requests")}>
              <Requests employee={person} onFix={() => setFixing(null)} />
            </Section>
          </div>
          <div className="ppl-col">
            <Suspense fallback={<ListSkeleton rows={5} />}>
              <Month employee={person} onFix={(day) => setFixing(day)} />
              <Pay employee={person} />
            </Suspense>
          </div>
        </div>
      )}
      {fixing !== false && person && (
        <Suspense fallback={<FormSkeleton fields={3} />}>
          <Fix employee={person.id} day={fixing} onClose={() => setFixing(false)} />
        </Suspense>
      )}
    </div>
  );
}
