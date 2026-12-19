// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Jonathan Mills
// The Policy Editor (doc/policy-editor.md): policies kept in the web UI's
// table and written to their own config files, never to hand-written ones.
//   /policy-editor               the policies, those in configuration files
//                                (read-only), and the reconcile report
//   /policy-editor/new           step 1: choose a policy type
//   /policy-editor/new/:type     step 2: configure it (qualified context)
//   /policy-editor/edit/:id      change or delete a policy
// The form is built from the back end's one schema (/policy-editor/schema);
// every change is checked by the schema and by the core's own parser
// (preview) before Save is offered. The "Raw" pane shows the file exactly as
// it is written.
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Link, useNavigate, useParams } from "react-router-dom";
import {
  api, ApiError, PeRejected, PeSchemaChange, type PeAttribute, type PeBlock, type PeCheck, type PeCondition, type PeConfiguredList, type PeConfigured, type PeDoc, type PeFieldError,
  type Me, type PeFiles, type PeLevel, type PeGroup, type PeImpact, type PeSaved, type PeListItem, type PePolicy, type PePreview, type PeReport, type PeRule,
  type PeSample, type PeSchema, type PeTrigger, type PeType,
} from "../api";
import { useMe, can } from "../App";
import { ago, bytes, int } from "../format";

const now = () => Math.floor(Date.now() / 1000);
const isGroup = (x: PeCondition | PeGroup): x is PeGroup => "items" in x;
const DOC_LINE = "# lamplighter-policy-doc: ";

// ---- shared bits -------------------------------------------------------

function useSchema() {
  const [schema, setSchema] = useState<PeSchema | null>(null);
  const [err, setErr] = useState<{ status: number; msg: string } | null>(null);
  useEffect(() => {
    api.peSchema().then(setSchema)
      .catch((e) => setErr({ status: e instanceof ApiError ? e.status : 0, msg: String(e.message ?? e) }));
  }, []);
  return { schema, err };
}

function LoadError({ err, what }: { err: { status: number; msg: string }; what: string }) {
  return (
    <section className="panel"><div className="empty">
      <h2>{err.status === 404 && /not enabled/.test(err.msg) ? "The policy editor is not enabled" : `${what} could not load`}</h2>
      <p className="muted">{err.status === 404 && /not enabled/.test(err.msg)
        ? <>Set <code>policy_editor.enabled</code> in the web UI configuration. See <code>doc/policy-editor.md</code>.</>
        : err.msg}</p>
    </div></section>
  );
}

function TypeMark({ t }: { t: Pick<PeType, "title" | "destructive"> | undefined; }) {
  if (!t) return null;
  return t.destructive
    ? <span className="status bad" title="Deletes or changes data"><span className="badge-dot" aria-hidden="true">!</span>{t.title} · destructive</span>
    : <span className="chip">{t.title}</span>;
}

function Banners({ writeEnabled, restart, fsName }: { writeEnabled: boolean; restart: boolean; fsName?: string }) {
  return (
    <>
      {!writeEnabled && <p className="note">Writes are off (<code>policy_editor.write_enabled</code>): saving updates the stored
        policies only, and reconcile reports what it would write. The policy files change once an administrator turns writes on.</p>}
      {restart && <p className="note pe-warn">Policy files changed. Restart <code>lamplighter@{fsName ?? "<fs>"}</code> for the daemon to
        load them: it does not reload policies on SIGHUP.</p>}
    </>
  );
}

// ---- list + reconcile ----------------------------------------------------

export function PolicyEditorList() {
  const me = useMe();
  const { schema, err } = useSchema();
  const [list, setList] = useState<{ policies: PeListItem[]; write_enabled: boolean; restart_required: boolean } | null>(null);
  const [report, setReport] = useState<PeReport | null>(null);
  const [busy, setBusy] = useState("");
  const [msg, setMsg] = useState("");
  const load = () => {
    api.pePolicies().then(setList).catch(() => {});
    api.peReport().then((r) => setReport(r.report)).catch(() => {});
  };
  useEffect(load, []);
  if (err) return <LoadError err={err} what="The policy editor" />;
  if (!schema || !list) return <div className="page-head"><div><h1>Policy editor</h1><p>Loading…</p></div></div>;

  const mayEdit = can(me, "policy.edit");
  const mayReconcile = can(me, "policy.reconcile");
  const typeOf = (k: string) => schema.types.find((t) => t.key === k);
  const waiting = list.policies.filter((p) => p.pending_approval);
  const run = (label: string, apply: boolean, adopt = false) => {
    if (apply && !confirm(adopt ? "Adopt the editor-written files into the stored policies?"
      : "Apply the reconcile: rewrite, move aside and quarantine files as listed?")) return;
    setBusy(label); setMsg("");
    api.peReconcile(apply, adopt).then((r) => { setReport(r.report); load(); })
      .catch((e) => setMsg(String(e.message ?? e))).finally(() => setBusy(""));
  };

  return (
    <>
      <div className="page-head">
        <div><h1>Policy editor</h1>
          <p>Policies made here are stored by the web UI and written to their own files in <code>{schema.editor.managed_dir}</code>.
            Hand-written configuration is shown below, and never changed.</p></div>
        {mayEdit && <div className="actions"><Link className="btn" to="/policy-editor/new">New policy</Link></div>}
      </div>
      <Banners writeEnabled={list.write_enabled} restart={list.restart_required} fsName={schema.editor.fs_name} />
      {waiting.length > 0 && <p className="note pe-warn">{waiting.length} destructive polic{waiting.length === 1 ? "y waits" : "ies wait"} for
        confirmation: {waiting.map((p, i) => <span key={p.id}>{i ? ", " : ""}<Link to={`/policy-editor/edit/${p.id}`}><code>{p.id}</code></Link></span>)}.
        {waitingNote(waiting, me)}</p>}

      <section className="panel" aria-label="Policies">
        <div className="panel-head"><h2>Policies</h2><span className="meta">{list.policies.length} stored · filesystem <code>{schema.editor.fs_name}</code></span></div>
        <div className="panel-body" style={{ overflowX: "auto" }}>
          {!list.policies.length ? <p className="muted">No policies yet{mayEdit ? ": create one with New policy." : "."}</p> : (
            <table className="data-table pe-table">
              <thead><tr><th>Policy</th><th>Type</th><th>State</th><th>Revision</th><th>Changed</th></tr></thead>
              <tbody>{list.policies.map((p) => (
                <tr key={p.id}>
                  <td className="pe-wrap">
                    <Link to={`/policy-editor/edit/${p.id}`}><code>{p.id}</code></Link>
                    {p.description && <span className="muted"> · {p.description}</span>}
                    {p.summary && <div className="muted pe-small">{p.summary}</div>}
                  </td>
                  <td><TypeMark t={typeOf(p.type) ?? { title: p.type, destructive: !!p.destructive }} /></td>
                  <td>{p.problems.length
                    ? <span className="status bad" title={p.problems.join("\n")}><span className="badge-dot" aria-hidden="true">!</span>not written: {p.problems[0]}</span>
                    : p.pending_approval
                      ? <span className="status bad pe-pending" title={`Revision ${p.revision} by ${p.author} waits for a second person`}>
                          <span className="badge-dot pe-warn-dot" aria-hidden="true">?</span>awaiting approval
                          {p.approved_revision ? ` · rev. ${p.approved_revision} in force` : " · not in force"}</span>
                    : p.changes_schema && p.enabled && p.schema !== "ready"
                      ? <span className="status bad pe-pending" title="Its columns are not in the database yet">
                          <span className="badge-dot pe-warn-dot" aria-hidden="true">⚙</span>{p.schema === "staged"
                            ? "schema change staged: run --alter-db" : p.schema === "pending" ? "needs a schema change" : "schema unknown"}</span>
                    : p.enabled ? <span className="status ok"><span className="badge-dot" aria-hidden="true">✓</span>enabled</span>
                      : <span className="muted">disabled</span>}</td>
                  <td className="num">{p.revision}</td>
                  <td>{ago(now() - p.modified_at)} · <code>{p.modified_by}</code></td>
                </tr>))}</tbody>
            </table>)}
        </div>
      </section>

      <ConfiguredPolicies />

      <section className="panel" aria-label="Reconcile">
        <div className="panel-head">
          <h2>Files on disk</h2>
          <span className="meta">{report ? `${report.mode === "report" ? "report" : "applied"} ${ago(now() - report.at)}` : "no reconcile yet"}</span>
        </div>
        <div className="panel-body">
          <p className="muted" style={{ marginBottom: 10 }}>Reconcile makes the managed directory match the stored policies: missing files are written,
            changed ones are moved to history and rewritten, unknown ones are quarantined (never deleted).
            The hand-written configuration needs one line: <code className="cmd">{schema.editor.index_include}</code></p>
          {report && <ReconcileReport report={report} />}
          {mayReconcile && (
            <div className="form-row" style={{ marginTop: 12 }}>
              <button className="btn btn-ghost" type="button" disabled={!!busy} onClick={() => run("check", false)}>{busy === "check" ? "Checking…" : "Check now"}</button>
              <button className="btn" type="button" disabled={!!busy || !list.write_enabled} onClick={() => run("apply", true)}
                title={list.write_enabled ? undefined : "Writes are off"}>{busy === "apply" ? "Applying…" : "Apply"}</button>
              {report && report.adoptable.length > 0 &&
                <button className="btn btn-ghost" type="button" disabled={!!busy || !list.write_enabled} onClick={() => run("adopt", true, true)}>
                  Adopt {report.adoptable.length} file{report.adoptable.length === 1 ? "" : "s"}</button>}
            </div>)}
          {mayReconcile && report?.status === "identity-mismatch" && <ConfirmIdentity schema={schema} done={load} />}
          {msg && <p className="error-line">{msg}</p>}
        </div>
      </section>
    </>
  );
}

// ---- policies in the site's own configuration files (read-only) ------------

const EFFECT: Record<PeConfigured["effect"], ReactNode> = {
  deletes: <span className="status bad" title="Deletes data"><span className="badge-dot" aria-hidden="true">!</span>destructive</span>,
  command: <span className="status bad pe-pending" title="What it does depends on the command">
    <span className="badge-dot pe-warn-dot" aria-hidden="true">?</span>runs a command</span>,
  acts: <span className="chip">deletes nothing</span>,
  idle: <span className="muted">does nothing</span>,
};

const where = (at: PeBlock["at"]) => `${at.file ?? "(unknown file)"}:${at.line}`;

function ConfiguredPolicies() {
  const [list, setList] = useState<PeConfiguredList | null>(null);
  const [err, setErr] = useState("");
  useEffect(() => { api.peConfigured().then(setList).catch((e) => setErr(String(e.message ?? e))); }, []);
  const n = list?.available ? list.policies.length : 0;
  return (
    <section className="panel" aria-label="Policies defined in configuration files">
      <div className="panel-head"><h2>Defined in configuration files</h2>
        <span className="meta">{list?.available ? `${n} polic${n === 1 ? "y" : "ies"} · read-only` : "read-only"}</span></div>
      <div className="panel-body">
        <p className="muted" style={{ marginBottom: 10 }}>Written by an administrator, outside this page: nobody approved them here, and they
          are changed only in their files. This is what the files say now; the daemon may still run what it loaded earlier.</p>
        {err ? <p className="error-line">{err}</p>
          : !list ? <p className="muted">Reading the configuration…</p>
          : !list.available ? (
            <div><p className="error-line">The configuration could not be read, so its policies are not shown.</p>
              <ul className="pe-list">{list.errors.map((e, i) =>
                <li key={i}>{e.message}{e.file && <> (<code>{e.file}{e.line ? `:${e.line}` : ""}</code>)</>}</li>)}</ul></div>)
          : !n ? <p className="muted">No policy is defined in the configuration files.</p> : (
            <div style={{ overflowX: "auto" }}>
              <table className="data-table pe-table">
                <thead><tr><th>Policy</th><th>Effect</th></tr></thead>
                <tbody>{list.policies.map((p) => (
                  <tr key={p.name}>
                    <td className="pe-wrap pe-configured">
                      <code>{p.name}</code><span className="muted"> · {where(p.at)}</span>
                      <div className="muted pe-small">{p.summary}</div>
                      <details className="pe-small"><summary>Show its configuration</summary>
                        {p.blocks.map((b, i) => (
                          <div key={i} className="pe-raw">
                            <div className="pe-raw-head"><span className="muted">{where(b.at)}</span></div>
                            <pre className="pe-code pe-block">{b.text}</pre>
                          </div>))}
                      </details>
                    </td>
                    <td>{EFFECT[p.effect]}</td>
                  </tr>))}</tbody>
              </table>
            </div>)}
        {list?.available && list.warnings.length > 0 && (
          <div className="note pe-warn pe-small" style={{ marginTop: 10 }}>The engine warns about the configuration:
            <ul className="pe-list">{list.warnings.map((w, i) => <li key={i}>{w}</li>)}</ul></div>)}
      </div>
    </section>
  );
}

const STATUS_TEXT: Record<string, string> = {
  ok: "In line", locked: "Another instance is reconciling", "identity-mismatch": "Identity mismatch: nothing written",
  "adopt-pending": "First run: files waiting to be adopted", "checker-unavailable": "Syntax checker unavailable: nothing written",
  "check-failed": "Syntax check failed: nothing written", error: "Failed",
};

function ReconcileReport({ report }: { report: PeReport }) {
  const verb = (a: PeReport["actions"][number]) => report.mode === "report" ? "would " + a.kind : a.error ? "failed: " + a.kind : a.kind;
  return (
    <div style={{ display: "grid", gap: 8 }}>
      <span className={"status " + (report.status === "ok" ? "ok" : "bad")}>
        <span className="badge-dot" aria-hidden="true">{report.status === "ok" ? "✓" : "!"}</span>
        {STATUS_TEXT[report.status] ?? report.status}{report.actions.length ? ` · ${report.actions.length} change${report.actions.length === 1 ? "" : "s"}` : ""}
      </span>
      {report.message && <p className="muted">{report.message}</p>}
      {report.actions.length > 0 && (
        <div style={{ overflowX: "auto" }}>
          <table className="data-table">
            <thead><tr><th>File</th><th>Action</th><th>Reason</th><th>Moved to</th></tr></thead>
            <tbody>{report.actions.map((a, i) => (
              <tr key={i}><td><code>{a.target}</code></td><td className={a.error ? "error-line" : ""}>{verb(a)}</td>
                <td>{a.reason}</td><td>{a.moved_to ? <code>{a.moved_to}</code> : a.error ?? ""}</td></tr>))}</tbody>
          </table>
        </div>)}
      {Object.keys(report.invalid).length > 0 && (
        <div><b>Not written (fail validation):</b>
          <ul className="pe-list">{Object.entries(report.invalid).map(([id, why]) =>
            <li key={id}><Link to={`/policy-editor/edit/${id}`}><code>{id}</code></Link>: {why.join("; ")}</li>)}</ul></div>)}
      {report.protected.length > 0 && (
        <p className="note pe-warn pe-small">Kept in place: {report.protected.map((n) => <code key={n}> {n}</code>)}. Each defines columns in
          the database; removing it is a schema change (delete the policy, confirming it, during maintenance).</p>)}
      {report.pruned.length > 0 && (
        <p className="muted pe-small">History: {report.pruned.length} old cop{report.pruned.length === 1 ? "y" : "ies"} past
          retention {report.mode === "report" ? "would be" : "were"} deleted (the stored history keeps their text).</p>)}
      {report.identity_mismatch.length > 0 && (
        <p className="muted">Written for: {[...new Set(report.identity_mismatch.map((m) => `${m.fs_name} / ${m.db_name}`))].join(", ")}</p>)}
    </div>
  );
}

function ConfirmIdentity({ schema, done }: { schema: PeSchema; done: () => void }) {
  const [fs, setFs] = useState("");
  const [db, setDb] = useState("");
  const [err, setErr] = useState("");
  return (
    <form className="pe-confirm" onSubmit={(e) => {
      e.preventDefault(); setErr("");
      api.peConfirmIdentity(fs, db).then(done).catch((x) => setErr(String(x.message ?? x)));
    }}>
      <p>The stored policies were written for another filesystem or database (for example a restored copy). If they really belong
        here, type this installation's names to confirm: <code>{schema.editor.fs_name}</code> and <code>{schema.editor.db_name}</code>.</p>
      <div className="form-row">
        <input className="search" aria-label="Filesystem name" placeholder="filesystem" value={fs} onChange={(e) => setFs(e.target.value)} />
        <input className="search" aria-label="Database name" placeholder="database" value={db} onChange={(e) => setDb(e.target.value)} />
        <button className="btn" type="submit" disabled={fs !== schema.editor.fs_name || db !== schema.editor.db_name}>Confirm</button>
      </div>
      {err && <p className="error-line">{err}</p>}
    </form>
  );
}

// ---- step 1: the type catalog --------------------------------------------

export function PolicyEditorNew() {
  const { schema, err } = useSchema();
  const me = useMe();
  if (err) return <LoadError err={err} what="The policy types" />;
  if (!schema) return <div className="page-head"><div><h1>New policy</h1><p>Loading…</p></div></div>;
  if (!can(me, "policy.edit")) return <section className="panel"><div className="empty"><h2>You may not create policies</h2>
    <p className="muted">It needs the <code>policy.edit</code> permission.</p></div></section>;
  return (
    <>
      <div className="page-head"><div><h1>New policy</h1><p>Choose what the policy does. The next step shows only the settings that type takes.</p></div></div>
      <div className="grid">
        {schema.types.map((t) => (
          <Link key={t.key} to={`/policy-editor/new/${t.key}`} className={"panel span-4 pe-type" + (t.destructive ? " destructive" : "")}>
            <div className="panel-head"><h2>{t.title}</h2>{t.destructive ? <TypeMark t={t} />
              : t.changes_schema ? <span className="chip pe-schema-chip">changes the schema</span>
              : <span className="chip">changes nothing</span>}</div>
            <div className="panel-body"><p className="muted">{t.description}</p>
              <p className="pe-small muted" style={{ marginTop: 8 }}>Action <code>{t.action}</code></p></div>
          </Link>))}
      </div>
      <p className="muted">Purge, archive, rmdir and checksum policies come later; destructive types will need a second person to approve them.</p>
    </>
  );
}

// ---- step 2: the form ------------------------------------------------------

const DEFAULTS: Record<string, string | number> = { duration: "30d", size: "1GB", int: 0, type: "file", pattern: "", name: "" };

function newDoc(type: string): PeDoc {
  return { id: "", type, description: "", enabled: true, triggers: [], params: {},
    rules: [{ name: "rule1", fileclasses: [], condition: { match: "all", items: [{ attr: "last_access", op: ">", value: "30d" }] } }] };
}

/** What is sent: empty optional settings left out. */
function clean(d: PeDoc): PeDoc {
  const params = Object.fromEntries(Object.entries(d.params).filter(([, v]) => v !== null && v !== "" && v !== undefined));
  const triggers = d.triggers.map((t) => t.kind === "global_usage" ? t : { kind: t.kind, check_interval: t.check_interval });
  return { ...d, params, triggers };
}

export function PolicyEditorForm() {
  const { type: typeParam, id } = useParams();
  const nav = useNavigate();
  const me = useMe();
  const { schema, err } = useSchema();
  const [doc, setDoc] = useState<PeDoc | null>(typeParam ? newDoc(typeParam) : null);
  const [stored, setStored] = useState<PePolicy | null>(null);
  const [loadErr, setLoadErr] = useState<{ status: number; msg: string } | null>(null);
  const [preview, setPreview] = useState<PePreview | null>(null);
  const [checking, setChecking] = useState(false);
  const [saving, setSaving] = useState(false);
  const [saveMsg, setSaveMsg] = useState<{ ok: boolean; text: string; files?: PeFiles } | null>(null);
  const seq = useRef(0);
  const [retry, setRetry] = useState(0);   // bumped when the checker was busy (503)
  const [impact, setImpact] = useState<PeImpact | null>(null);

  useEffect(() => {
    if (!id) return;
    api.pePolicy(id).then((p) => { setStored(p); setDoc({ ...newDoc(p.doc.type), ...p.doc }); document.title = `${p.id} · Policy editor · Lamplighter`; })
      .catch((e) => setLoadErr({ status: e instanceof ApiError ? e.status : 0, msg: String(e.message ?? e) }));
  }, [id]);

  const mayEdit = can(me, "policy.edit");
  // realtime: schema + the core's parser, debounced; stale answers dropped.
  // Without policy.edit (no preview), the stored text and summary are shown.
  useEffect(() => {
    if (!doc) return;
    if (!mayEdit) {
      if (stored) setPreview({ valid: !stored.errors.length, errors: stored.errors, text: stored.text, summary: stored.summary, check: null });
      return;
    }
    const mine = ++seq.current;
    setChecking(true);
    const t = setTimeout(() => {
      api.pePreview(clean(doc)).then((p) => { if (mine === seq.current) { setPreview(p); setChecking(false); } })
        .catch((e) => {
          if (mine !== seq.current) return;
          // busy checker: ask again shortly (the newest form state only)
          if (e instanceof ApiError && e.status === 503) setTimeout(() => { if (mine === seq.current) setRetry((n) => n + 1); }, 2000);
          else setChecking(false);
        });
    }, 450);
    return () => clearTimeout(t);
  }, [doc, stored, mayEdit, retry]);

  // tier 1 impact: cheap (the collector's histogram), debounced with the preview
  useEffect(() => {
    if (!doc) return;
    if (!mayEdit) {
      if (id) api.peStoredImpact(id).then(setImpact).catch(() => setImpact(null));
      return;
    }
    const t = setTimeout(() => {
      api.peImpact(clean(doc)).then(setImpact).catch(() => setImpact(null));
    }, 450);
    return () => clearTimeout(t);
  }, [doc, mayEdit, id]);

  if (err) return <LoadError err={err} what="The policy editor" />;
  if (loadErr) return <LoadError err={loadErr} what="This policy" />;
  if (!schema || !doc) return <div className="page-head"><div><h1>Policy</h1><p>Loading…</p></div></div>;
  const ptype = schema.types.find((t) => t.key === doc.type);
  if (!ptype) return <section className="panel"><div className="empty"><h2>Unknown policy type</h2><Link to="/policy-editor/new">Choose a type</Link></div></section>;
  const isNew = !id;

  const errors: PeFieldError[] = preview?.errors ?? [];
  const checkErrors = preview?.check?.errors ?? [];
  const at = (path: string) => [
    ...errors.filter((e) => e.field === path).map((e) => e.message),
    ...checkErrors.filter((e) => e.field === path).map((e) => e.message)];
  const under = (path: string) => [
    ...errors.filter((e) => e.field === path || e.field?.startsWith(path + ".") || e.field?.startsWith(path + "[")).map((e) => e.message),
    ...checkErrors.filter((e) => e.field === path || e.field?.startsWith(path + ".") || e.field?.startsWith(path + "[")).map((e) => e.message)];

  const set = (patch: Partial<PeDoc>) => { setDoc({ ...doc, ...patch }); setSaveMsg(null); };
  const setRule = (i: number, r: PeRule) => set({ rules: doc.rules.map((x, j) => (j === i ? r : x)) });
  const setTrigger = (i: number, t: PeTrigger) => set({ triggers: doc.triggers.map((x, j) => (j === i ? t : x)) });
  const ready = !!preview && preview.valid && !checking;

  const save = () => {
    setSaving(true); setSaveMsg(null);
    const body = clean(doc);
    (isNew ? api.peCreate(body) : api.peUpdate(body, stored!.revision))
      .then((r) => {
        savedMsg(r);
        if (isNew) nav(`/policy-editor/edit/${body.id}`, { replace: true });
        else api.pePolicy(body.id).then(setStored).catch(() => {});
      })
      .catch((e) => {
        if (e instanceof PeSchemaChange) {
          // a delete-like change of a policy whose columns exist: confirm it,
          // or leave the explanation confirmSchema gave (no overwrite)
          if (isNew || !confirmSchema(e, body.id)) return;
          return api.peUpdate(body, stored!.revision, true).then((r) => {
            savedMsg(r, MAINT_NOTE);
            api.pePolicy(body.id).then(setStored).catch(() => {});
          }).catch((e2) => setSaveMsg({ ok: false, text: String(e2.message ?? e2) }));
        }
        if (e instanceof PeRejected) { setPreview({ ...e.body, valid: false }); setSaveMsg({ ok: false, text: e.body.detail }); }
        else setSaveMsg({ ok: false, text: String(e.message ?? e) });
      })
      .finally(() => setSaving(false));
  };
  // the outcome of a save: a draft awaiting approval says so (never a bare "saved")
  const savedMsg = (r: PeSaved, extra = "") => {
    const files = r.pending_approval && r.files?.written && !r.files.actions?.length ? undefined : r.files;
    setSaveMsg({ ok: true, files,
      text: (!r.pending_approval ? `Saved as revision ${r.revision}.`
        : r.approved_revision ? `Saved as revision ${r.revision}, a draft. Revision ${r.approved_revision} stays in force (and keeps deleting what it matches) until ${approverOf(r.approval)} approves this one.`
        : `Saved as revision ${r.revision}, a draft. It deletes nothing until ${approverOf(r.approval)} approves it.`)
        + (extra ? ` ${extra}` : "") });
  };
  const confirmSchema = (e: PeSchemaChange, id: string) => {
    if (!can(me, "policy.reconcile")) {
      setSaveMsg({ ok: false, text: `${e.message}. That needs someone with policy.reconcile.` });
      return false;
    }
    return prompt(`${e.message}.\n\nThis is a maintenance step:\n  ${e.maintenance.join("\n  ")}\n\nType the policy's name to confirm:`) === id;
  };
  const remove = () => {
    if (!stored || !confirm(`Delete the policy ${stored.id}? Its file is moved to the history directory.`)) return;
    api.peDelete(stored.id, stored.revision).then(() => nav("/policy-editor")).catch((e) => {
      if (e instanceof PeSchemaChange && confirmSchema(e, stored.id))
        api.peDelete(stored.id, stored.revision, true).then(() => nav("/policy-editor"))
          .catch((e2) => setSaveMsg({ ok: false, text: String(e2.message ?? e2) }));
      else if (!(e instanceof PeSchemaChange)) setSaveMsg({ ok: false, text: String(e.message ?? e) });
    });
  };

  return (
    <>
      <div className="page-head">
        <div style={{ minWidth: 0 }}>
          <h1>{isNew ? `New ${ptype.title.toLowerCase()} policy` : <code>{doc.id}</code>} <TypeMark t={ptype} /></h1>
          <p>{ptype.description}</p>
        </div>
        <div className="actions">
          {mayEdit && <button className="btn" type="button" onClick={save} disabled={!ready || saving}
            title={ready ? undefined : "Fix the errors first"}>{saving ? "Saving…" : "Save"}</button>}
          <Link className="btn btn-ghost" to="/policy-editor">{mayEdit ? "Cancel" : "Back"}</Link>
          {mayEdit && !isNew && <button className="btn btn-ghost" type="button" onClick={remove}>Delete</button>}
        </div>
      </div>
      {saveMsg && (
        <div className={"note" + (saveMsg.ok ? "" : " pe-bad")} role="status">
          <span className={saveMsg.ok ? "" : "error-line"}>{saveMsg.text}</span>
          {saveMsg.files && <> {saveMsg.files.written
            ? <>Files written{saveMsg.files.restart_required ? <>: restart <code>lamplighter@{schema.editor.fs_name}</code> to load them.</> : "."}</>
            : <>Files not written: {saveMsg.files.reason}</>}</>}
        </div>)}

      {ptype.destructive && (
        <p className="note pe-bad"><b>This policy deletes {ptype.noun} owned by others.</b> A saved change is a draft: nothing on disk
          changes until management (<code>policy.approve_large</code>) reviews and confirms it, never the person who made it
          {schema.approval_rules?.peer_approval ? " (this site lets an approver confirm small, bounded ones)" : ""}. Disabling or
          deleting it takes effect at once.</p>)}
      {ptype.changes_schema && (stored
        ? <SchemaPanel p={stored} onChange={() => api.pePolicy(stored.id).then(setStored).catch(() => {})} />
        : <p className="note pe-warn">This type adds columns to the database. Once saved, it is written only after an operator
            stages the schema change for a maintenance window and runs <code>lamplighter --alter-db</code>: the daemon will not start
            with it before then.</p>)}
      {stored?.pending_approval && <ApprovalPanel p={stored} onApproved={(files) => {
        // the panel goes once the policy is approved: its outcome is shown here
        setSaveMsg({ ok: true, text: `Revision ${stored.revision} approved.`, files });
        api.pePolicy(stored.id).then(setStored).catch(() => {});
      }} />}

      <div className="grid">
        <div className="span-7 pe-col">
          <fieldset className="pe-fieldset" disabled={!mayEdit}>
            <section className="panel" aria-label="Basics">
              <div className="panel-head"><h2>Basics</h2></div>
              <div className="panel-body">
                <div className="form-grid">
                  <label className="field">Policy name (also the file name)
                    <input className="search" value={doc.id} disabled={!isNew} required maxLength={40} placeholder="e.g. stale_scratch"
                      onChange={(e) => set({ id: e.target.value })} aria-invalid={at("id").length > 0} />
                    <Errs list={at("id")} /></label>
                  <label className="field">Description (optional)
                    <input className="search" value={doc.description} maxLength={200} placeholder="one line"
                      onChange={(e) => set({ description: e.target.value })} />
                    <Errs list={at("description")} /></label>
                  <label className="field pe-check">
                    <span><input type="checkbox" checked={doc.enabled} onChange={(e) => set({ enabled: e.target.checked })} /> Enabled</span>
                    <span className="muted">Off: kept here, not written to the configuration.</span></label>
                </div>
              </div>
            </section>

            {doc.rules.map((r, i) => (
              <RuleEditor key={i} i={i} rule={r} schema={schema} ptype={ptype} count={doc.rules.length}
                onChange={(x) => setRule(i, x)} onRemove={() => set({ rules: doc.rules.filter((_, j) => j !== i) })}
                at={at} under={under} />))}
            {doc.rules.length < schema.limits.rules && (
              <div className="form-row">
                <button className="btn btn-ghost" type="button" onClick={() => set({ rules: [...doc.rules,
                  { name: `rule${doc.rules.length + 1}`, fileclasses: [], condition: { match: "all", items: [] } }] })}>Add a rule</button>
                {!doc.rules.some((r) => r.name === "default") &&
                  <button className="btn btn-ghost" type="button" onClick={() => set({ rules: [...doc.rules,
                    { name: "default", fileclasses: [], condition: { match: "all", items: [] } }] })}>Add the default rule</button>}
              </div>)}

            <section className="panel" aria-label="When it runs">
              <div className="panel-head"><h2>When it runs</h2><span className="meta">triggers</span></div>
              <div className="panel-body">
                {!doc.triggers.length && <p className="muted">No trigger: the policy runs only when started by hand
                  (<code>lamplighter --run={doc.id || "<name>"}</code>).</p>}
                {doc.triggers.map((t, i) => (
                  <div key={i} className="pe-row">
                    <select className="select" aria-label="Trigger" value={t.kind}
                      onChange={(e) => setTrigger(i, { kind: e.target.value, check_interval: t.check_interval,
                        ...(e.target.value === "global_usage" ? { high_pct: 90, low_pct: 80 } : {}) })}>
                      {ptype.triggers.map((k) => <option key={k} value={k}>{TRIGGER_TEXT[k] ?? k}</option>)}
                    </select>
                    {t.kind === "global_usage" && <>
                      <span className="muted">above</span>
                      <input className="search pe-num" type="number" min={0} max={100} step="any" aria-label="Start above (% full)"
                        value={t.high_pct ?? ""} onChange={(e) => setTrigger(i, { ...t, high_pct: numOrNull(e.target.value) })} />
                      <span className="muted">% full, down to</span>
                      <input className="search pe-num" type="number" min={0} max={100} step="any" aria-label="Stop at (% full)"
                        value={t.low_pct ?? ""} onChange={(e) => setTrigger(i, { ...t, low_pct: numOrNull(e.target.value) })} />
                      <span className="muted">%, checked</span></>}
                    <span className="muted">every</span>
                    <UnitInput value={t.check_interval} units={schema.duration_units} label="Interval"
                      onChange={(v) => setTrigger(i, { ...t, check_interval: v })} />
                    <button className="copy" type="button" aria-label="Remove trigger" onClick={() => set({ triggers: doc.triggers.filter((_, j) => j !== i) })}>✕</button>
                    <Errs list={under(`triggers[${i}]`)} />
                  </div>))}
                {doc.triggers.length < schema.limits.triggers &&
                  <button className="btn btn-ghost" type="button" style={{ alignSelf: "flex-start" }}
                    onClick={() => set({ triggers: [...doc.triggers, { kind: "periodic", check_interval: "1h" }] })}>Add a trigger</button>}
              </div>
            </section>

            <details className="panel pe-details">
              <summary className="panel-head"><h2>Advanced</h2><span className="meta">how much each run does</span></summary>
              <div className="panel-body">
                <div className="form-grid">
                  {ptype.archive_id && <label className="field">HSM backend (archive_id)
                    <input className="search" type="number" min={0} value={doc.params.archive_id ?? ""}
                      onChange={(e) => set({ params: { ...doc.params, archive_id: numOrNull(e.target.value) } })} placeholder="the site default" />
                    <Errs list={under("params.archive_id")} /></label>}
                  <label className="field">Threads
                    <input className="search" type="number" min={1} max={256} value={doc.params.nb_threads ?? ""}
                      onChange={(e) => set({ params: { ...doc.params, nb_threads: numOrNull(e.target.value) } })} placeholder="core default" />
                    <Errs list={under("params.nb_threads")} /></label>
                  <label className="field">At most {ptype.noun} per run
                    <input className="search" type="number" min={1} value={doc.params.max_action_count ?? ""}
                      onChange={(e) => set({ params: { ...doc.params, max_action_count: numOrNull(e.target.value) } })} placeholder="no limit" />
                    <Errs list={under("params.max_action_count")} /></label>
                  {ptype.volume_limit && <div className="field">At most volume per run
                    <span className="field-pair">
                      {doc.params.max_action_volume
                        ? <><UnitInput value={doc.params.max_action_volume} units={schema.size_units} label="Volume"
                            onChange={(v) => set({ params: { ...doc.params, max_action_volume: v } })} />
                          <button className="copy" type="button" aria-label="No volume limit"
                            onClick={() => set({ params: { ...doc.params, max_action_volume: null } })}>✕</button></>
                        : <button className="btn btn-ghost" type="button" onClick={() => set({ params: { ...doc.params, max_action_volume: "1TB" } })}>Set a limit</button>}
                    </span>
                    <Errs list={under("params.max_action_volume")} /></div>}
                  <label className="field">Order (oldest first by)
                    <select className="select" value={doc.params.lru_sort_attr ?? ""}
                      onChange={(e) => set({ params: { ...doc.params, lru_sort_attr: e.target.value || null } })}>
                      <option value="">type default ({ptype.sort_attrs[0]})</option>
                      {ptype.sort_attrs.map((a) => <option key={a} value={a}>{a}</option>)}
                    </select></label>
                </div>
              </div>
            </details>
          </fieldset>
        </div>

        <div className="span-5 pe-col">
          <Results preview={preview} checking={checking} />
          <ImpactPanel impact={impact} doc={doc} mayEdit={mayEdit} noun={ptype.noun} ptypeScope={ptype.scope_unknown} />
          {stored && <History p={stored} />}
        </div>
      </div>
    </>
  );
}

const TRIGGER_TEXT: Record<string, string> = { periodic: "Periodically", scheduled: "On a schedule", global_usage: "When the filesystem is full" };
const numOrNull = (v: string) => (v === "" ? null : Number(v));

function Errs({ list }: { list: string[] }) {
  if (!list.length) return null;
  return <span className="error-line pe-err" role="alert">{[...new Set(list)].join("; ")}</span>;
}

/** "30d" / "10GB": a number and a unit. */
function UnitInput({ value, units, label, onChange }: { value: string; units: string[]; label: string; onChange: (v: string) => void }) {
  const m = /^(\d*)([A-Za-z]*)$/.exec(value) ?? ["", "", units[0]];
  const n = m[1], u = units.includes(m[2]) ? m[2] : units[0];
  return (
    <span className="field-pair pe-unit">
      <input className="search pe-num" type="number" min={0} aria-label={label} value={n}
        onChange={(e) => onChange(`${e.target.value.replace(/\D/g, "")}${u}`)} />
      <select className="select" aria-label={`${label} unit`} value={u} onChange={(e) => onChange(`${n}${e.target.value}`)}>
        {units.map((x) => <option key={x} value={x}>{x}</option>)}
      </select>
    </span>
  );
}

function RuleEditor({ i, rule, schema, ptype, count, onChange, onRemove, at, under }: {
  i: number; rule: PeRule; schema: PeSchema; ptype: PeType; count: number;
  onChange: (r: PeRule) => void; onRemove: () => void;
  at: (p: string) => string[]; under: (p: string) => string[];
}) {
  const [fc, setFc] = useState("");
  const isDefault = rule.name === "default";
  const base = `rules[${i}]`;
  const known = new Map(schema.fileclasses.map((f) => [f.name, f]));
  const addFc = () => {
    const v = fc.trim();
    if (v && !rule.fileclasses.includes(v)) onChange({ ...rule, fileclasses: [...rule.fileclasses, v] });
    setFc("");
  };
  const ruleErrs = [...at(base), ...under(`${base}.name`), ...under(`${base}.fileclasses`)];
  return (
    <section className="panel" aria-label={`Rule ${rule.name}`}>
      <div className="panel-head">
        <h2>{isDefault ? "Default rule" : `Rule ${i + 1}`}</h2>
        <span className="meta">{isDefault ? "every entry no other rule targets" : `which ${ptype.noun}`}</span>
      </div>
      <div className="panel-body pe-rule">
        <div className="form-grid">
          {!isDefault && <label className="field">Rule name
            <input className="search" value={rule.name} maxLength={40} onChange={(e) => onChange({ ...rule, name: e.target.value })} /></label>}
          {!isDefault && (
            <div className="field">Fileclasses (from the hand-written configuration)
              <span className="chips">{rule.fileclasses.map((f) => (
                <span className="chip" key={f} title={known.has(f) ? `${int(known.get(f)!.entries)} entries, ${bytes(known.get(f)!.bytes)}` : "not seen by the collector"}>
                  {f}{known.has(f) ? <span className="muted"> · {bytes(known.get(f)!.bytes)}</span> : <span className="error-line"> · unknown?</span>}
                  <button className="copy" type="button" aria-label={`Remove ${f}`} onClick={() => onChange({ ...rule, fileclasses: rule.fileclasses.filter((x) => x !== f) })}>✕</button>
                </span>))}</span>
              <span className="field-pair">
                <input className="search" list={`pe-fc-${i}`} value={fc} placeholder="fileclass" aria-label="Add a fileclass"
                  onChange={(e) => setFc(e.target.value)} onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); addFc(); } }} />
                <button className="btn btn-ghost" type="button" onClick={addFc} disabled={!fc.trim()}>Add</button>
              </span>
              <datalist id={`pe-fc-${i}`}>{schema.fileclasses.filter((f) => !rule.fileclasses.includes(f.name)).map((f) =>
                <option key={f.name} value={f.name}>{`${int(f.entries)} entries, ${bytes(f.bytes)}`}</option>)}</datalist>
            </div>)}
        </div>
        <Errs list={ruleErrs} />
        <div className="pe-cond-head"><b>Conditions</b> <span className="muted">(none: every file the rule targets)</span></div>
        <GroupEditor g={rule.condition} path={`${base}.condition`} depth={1} schema={schema} ptype={ptype}
          onChange={(c) => onChange({ ...rule, condition: c })} at={at} under={under} />
        {count > 1 && <button className="btn btn-ghost" type="button" style={{ alignSelf: "flex-start", marginTop: 10 }} onClick={onRemove}>Remove this rule</button>}
      </div>
    </section>
  );
}

function GroupEditor({ g, path, depth, schema, ptype, onChange, onRemove, at, under }: {
  g: PeGroup; path: string; depth: number; schema: PeSchema; ptype: PeType;
  onChange: (g: PeGroup) => void; onRemove?: () => void;
  at: (p: string) => string[]; under: (p: string) => string[];
}) {
  const attrs = schema.attributes.filter((a) => ptype.attributes.includes(a.name));
  const setItem = (k: number, x: PeCondition | PeGroup) => onChange({ ...g, items: g.items.map((y, j) => (j === k ? x : y)) });
  const drop = (k: number) => onChange({ ...g, items: g.items.filter((_, j) => j !== k) });
  return (
    <div className={"pe-group" + (depth > 1 ? " nested" : "")}>
      {g.items.length > 1 && (
        <div className="pe-match">
          <span className="segmented" role="group" aria-label="Combine conditions">
            <button type="button" aria-pressed={g.match === "all"} onClick={() => onChange({ ...g, match: "all" })}>all of (and)</button>
            <button type="button" aria-pressed={g.match === "any"} onClick={() => onChange({ ...g, match: "any" })}>any of (or)</button>
          </span>
          {onRemove && <button className="copy" type="button" aria-label="Remove group" onClick={onRemove}>✕ group</button>}
        </div>)}
      <Errs list={at(path)} />
      {g.items.map((it, k) => {
        const p = `${path}.items[${k}]`;
        return isGroup(it)
          ? <GroupEditor key={k} g={it} path={p} depth={depth + 1} schema={schema} ptype={ptype}
              onChange={(x) => setItem(k, x)} onRemove={() => drop(k)} at={at} under={under} />
          : <ConditionRow key={k} c={it} attrs={attrs} schema={schema} onChange={(x) => setItem(k, x)} onRemove={() => drop(k)}
              errs={[...at(p), ...under(p).filter((m) => !at(p).includes(m))]} />;
      })}
      <div className="form-row">
        <button className="btn btn-ghost pe-small-btn" type="button"
          onClick={() => onChange({ ...g, items: [...g.items, firstCondition(attrs)] })}>+ condition</button>
        {depth < schema.limits.depth && <button className="btn btn-ghost pe-small-btn" type="button"
          onClick={() => onChange({ ...g, items: [...g.items, { match: g.match === "all" ? "any" : "all", items: [firstCondition(attrs)] }] })}>
          + group ({g.match === "all" ? "or" : "and"})</button>}
      </div>
    </div>
  );
}

/** A new condition row: the type's first offered attribute and its default
 *  value (never an attribute the type does not offer). */
function firstCondition(attrs: PeAttribute[]): PeCondition {
  const a = attrs[0];
  return { attr: a.name, op: a.ops.includes(">") ? ">" : "==", value: DEFAULTS[a.kind] };
}

const OP_TEXT: Record<string, Record<string, string>> = {
  duration: { ">": "more than … ago", ">=": "at least … ago", "<": "less than … ago", "<=": "at most … ago", "==": "exactly … ago", "!=": "not exactly … ago" },
  size: { ">": "larger than", ">=": "at least", "<": "smaller than", "<=": "at most", "==": "exactly", "!=": "not" },
  int: { ">": ">", ">=": "≥", "<": "<", "<=": "≤", "==": "=", "!=": "≠" },
  text: { "==": "is / matches", "!=": "is not / does not match" },
};

function ConditionRow({ c, attrs, schema, onChange, onRemove, errs }: {
  c: PeCondition; attrs: PeAttribute[]; schema: PeSchema; onChange: (c: PeCondition) => void; onRemove: () => void; errs: string[];
}) {
  const a = attrs.find((x) => x.name === c.attr) ?? attrs[0];
  const words = OP_TEXT[a.kind] ?? OP_TEXT.text;
  const pick = (name: string) => {
    const n = attrs.find((x) => x.name === name)!;
    onChange({ attr: name, op: n.ops.includes(c.op) && n.kind === a.kind ? c.op : n.ops.includes(">") ? ">" : "==",
      value: n.kind === a.kind ? c.value : DEFAULTS[n.kind] });
  };
  return (
    <div className="pe-row">
      <select className="select" aria-label="Attribute" value={a.name} onChange={(e) => pick(e.target.value)}>
        <optgroup label="Common">{attrs.filter((x) => !x.advanced).map((x) => <option key={x.name} value={x.name}>{x.label}</option>)}</optgroup>
        <optgroup label="Advanced">{attrs.filter((x) => x.advanced).map((x) => <option key={x.name} value={x.name}>{x.label}{x.lustre ? " (Lustre)" : ""}</option>)}</optgroup>
      </select>
      <select className="select" aria-label="Operator" value={c.op} onChange={(e) => onChange({ ...c, op: e.target.value })}>
        {a.ops.map((o) => <option key={o} value={o}>{words[o] ?? o}</option>)}
      </select>
      {a.kind === "duration" ? <UnitInput value={String(c.value)} units={schema.duration_units} label="Age" onChange={(v) => onChange({ ...c, value: v })} />
        : a.kind === "size" ? <UnitInput value={String(c.value)} units={schema.size_units} label="Size" onChange={(v) => onChange({ ...c, value: v })} />
        : a.kind === "int" ? <input className="search pe-num" type="number" min={0} aria-label="Value" value={String(c.value)}
            onChange={(e) => onChange({ ...c, value: e.target.value === "" ? "" : Number(e.target.value) })} />
        : a.kind === "type" ? <select className="select" aria-label="Value" value={String(c.value)} onChange={(e) => onChange({ ...c, value: e.target.value })}>
            {schema.entry_types.map((t) => <option key={t} value={t}>{t}</option>)}</select>
        : <input className="search" aria-label="Value" value={String(c.value)} maxLength={255}
            placeholder={a.name === "tree" || a.name === "path" ? "/path, wildcards * ? [ ] **" : "value, wildcards * ? [ ]"}
            onChange={(e) => onChange({ ...c, value: e.target.value })} />}
      <button className="copy" type="button" aria-label="Remove condition" onClick={onRemove}>✕</button>
      <Errs list={errs} />
    </div>
  );
}

// ---- result panes -----------------------------------------------------------

function Badge({ preview, checking }: { preview: PePreview | null; checking: boolean }) {
  if (checking || !preview) return <span className="muted">Checking…</span>;
  const n = preview.errors.length + (preview.check?.errors.length ?? 0);
  if (preview.check && !preview.check.available)
    return <span className="status bad"><span className="badge-dot pe-warn-dot" aria-hidden="true">?</span>Not checked</span>;
  if (preview.valid) return <span className="status ok"><span className="badge-dot" aria-hidden="true">✓</span>Valid</span>;
  return <span className="status bad"><span className="badge-dot" aria-hidden="true">!</span>{n} error{n === 1 ? "" : "s"}</span>;
}

function Results({ preview, checking }: { preview: PePreview | null; checking: boolean }) {
  const [raw, setRaw] = useState(false);
  const [copied, setCopied] = useState(false);
  const check: PeCheck | null = preview?.check ?? null;
  const badLines = useMemo(() => new Set((check?.errors ?? []).filter((e) => e.line !== null).map((e) => e.line!)), [check]);
  const lines = preview?.text ? preview.text.replace(/\n$/, "").split("\n") : [];
  const all: ReactNode[] = [
    ...(preview?.errors ?? []).map((e, i) => <li key={"s" + i}>{e.field && <code>{e.field}</code>} {e.message}</li>),
    ...(check?.errors ?? []).map((e, i) => <li key={"c" + i}>{e.line !== null && <code>line {e.line}</code>} {e.message}</li>)];
  const copy = () => { if (preview?.text) navigator.clipboard.writeText(preview.text).then(() => { setCopied(true); setTimeout(() => setCopied(false), 1500); }); };
  return (
    <section className="panel" aria-label="What this policy does">
      <div className="panel-head"><h2>What it does</h2><Badge preview={preview} checking={checking} /></div>
      <div className="panel-body pe-results">
        <p>{preview?.summary ?? <span className="muted">Fill in the form to see a summary.</span>}</p>
        {all.length > 0 && <ul className="pe-list error-line">{all}</ul>}
        {check && !check.available && <p className="muted">The core's syntax checker could not run, so nothing can be saved.</p>}
        <button type="button" className="pe-disclose" aria-expanded={raw} aria-controls="pe-raw" onClick={() => setRaw(!raw)}>
          <span aria-hidden="true">{raw ? "▾" : "▸"}</span> Show raw config</button>
        {raw && (
          <div id="pe-raw" className="pe-raw">
            <div className="pe-raw-head">
              <span className="muted">exactly as written to <code>{"<name>"}.conf</code></span>
              <button className="btn btn-ghost pe-small-btn" type="button" onClick={copy} disabled={!preview?.text}>{copied ? "Copied" : "Copy"}</button>
            </div>
            {lines.length ? (
              <pre className="pe-code" aria-label="Raw config">{lines.map((l, i) => (
                <div key={i} className={"pe-line" + (badLines.has(i + 1) ? " bad" : "")}>
                  <span className="pe-ln" aria-hidden="true">{i + 1}</span>
                  {l.startsWith(DOC_LINE)
                    // the embedded document: clipped on screen only (Copy gives the exact file)
                    ? <span className="pe-txt pe-docline" title="The policy document, encoded: lets the file be adopted and checked for edits">{l}</span>
                    : <span className="pe-txt">{l || " "}</span>}
                  {badLines.has(i + 1) && <span className="pe-sr"> (error on this line)</span>}
                </div>))}</pre>
            ) : <p className="muted">No config yet: fix the errors above.</p>}
          </div>)}
      </div>
    </section>
  );
}

// ---- schema-changing types (checksum, archive) --------------------------------

const MAINT_NOTE = "Run the maintenance steps (lamplighter --alter-db) before the daemon next starts.";

function SchemaPanel({ p, onChange }: { p: PePolicy; onChange: () => void }) {
  const me = useMe();
  const [msg, setMsg] = useState<{ ok: boolean; text: string } | null>(null);
  const mayStage = can(me, "policy.reconcile");
  const stage = (staged: boolean) => {
    const typed = staged ? prompt(`Stage the schema change of ${p.id}? Its file is written now, and the daemon will not start until ` +
      `"lamplighter --alter-db" has added its columns.\n\nType the policy's name to confirm:`) : p.id;
    if (typed === null) return;
    api.peStageSchema(p.id, staged, typed ?? "")
      .then(() => { setMsg({ ok: true, text: staged ? `Staged. ${MAINT_NOTE}` : "Unstaged: its file is no longer written." }); onChange(); })
      .catch((e) => setMsg({ ok: false, text: String(e.message ?? e) }));
  };
  const text: Record<string, string> = {
    ready: "Its columns are in the database: the policy is written like any other. Disabling it keeps its definition (and the columns); deleting it, or changing its type, drops them and is a maintenance step.",
    pending: "Its columns are not in the database yet, so it is not written: the daemon would not start with it. Stage the schema change for a maintenance window, then run the steps below.",
    staged: "Staged: its file is written, but its columns do not exist yet. Run the steps below before the daemon next starts (it will refuse to start until then).",
    unknown: "The database schema cannot be read just now.",
  };
  return (
    <section className={"panel" + (p.schema === "ready" ? "" : " pe-approval")} aria-label="Schema change">
      <div className="panel-head"><h2>Schema change</h2>
        <span className="meta">{p.schema === "ready" ? "columns present" : p.schema === "staged" ? "staged, columns missing" : p.schema === "pending" ? "columns missing" : "unknown"}</span></div>
      <div className="panel-body pe-results">
        <p>{text[p.schema ?? "unknown"]}</p>
        {p.schema !== "ready" && <>
          <p className="muted pe-small">Maintenance steps (at billions of entries, the middle one runs for hours):</p>
          <code className="cmd cmd-block">{p.maintenance.join("\n")}</code>
        </>}
        {mayStage && p.schema === "pending" && <button className="btn" type="button" style={{ alignSelf: "flex-start" }} onClick={() => stage(true)}>Begin the schema change</button>}
        {mayStage && p.schema === "staged" && <button className="btn btn-ghost" type="button" style={{ alignSelf: "flex-start" }} onClick={() => stage(false)}>Unstage</button>}
        {!mayStage && p.schema !== "ready" && <p className="muted pe-small">Staging needs the <code>policy.reconcile</code> permission.</p>}
        {msg && <p className={msg.ok ? "" : "error-line"}>{msg.text}</p>}
      </div>
    </section>
  );
}

// ---- two-person approval ---------------------------------------------------

// the list's note on waiting drafts: who confirms them, from each one's level
function waitingNote(waiting: PeListItem[], me: Me): string {
  const level = (p: PeListItem) => p.approval?.level;
  const mine = waiting.filter((p) => (level(p) === "peer" && can(me, "policy.approve"))
    || (level(p) === "management" && can(me, "policy.approve_large")));
  const refused = waiting.filter((p) => level(p) === "refused").length;
  const out = [mine.length ? ` Open ${mine.length === waiting.length ? "one" : "those you may confirm"} to review the change and confirm it.`
    : waiting.some((p) => level(p) === "management") ? " Management (policy.approve_large) confirms them."
    : waiting.some((p) => level(p) === "peer") ? " An approver (policy.approve) confirms them." : ""];
  if (refused) out.push(` ${refused} ${refused === 1 ? "is" : "are"} above the site's ceiling and must be edited first.`);
  return out.join("");
}

// who must approve, in words (doc/policy-editor.md, "Who approves")
function approverOf(level?: PeLevel | null): string {
  return level?.level === "management"
    ? `management (someone with policy.approve_large${level.reasons.length ? `: ${level.reasons.join(", ")}` : ""})`
    : "another person with policy.approve";
}

function ApprovalPanel({ p, onApproved }: { p: PePolicy; onApproved: (files: PeFiles) => void }) {
  const me = useMe();
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState<{ ok: boolean; text: string } | null>(null);
  const large = p.approval?.level === "management";
  const refused = p.approval?.level === "refused";
  const mayApprove = can(me, "policy.approve") && (!large || can(me, "policy.approve_large")) && !refused;
  // everyone who wrote part of the draft (the server's rule); null: unknown
  const own = p.draft_authors === null || (p.draft_authors ?? [p.author]).includes(me.uid);
  const approve = () => {
    if (!confirm(`Approve revision ${p.revision} of ${p.id}? Once the daemon is restarted, it deletes what this policy matches.`)) return;
    setBusy(true); setMsg(null);
    api.peApprove(p.id, p.revision)
      .then((r) => onApproved(r.files))
      .catch((e) => setMsg({ ok: false, text: String(e.message ?? e) })).finally(() => setBusy(false));
  };
  return (
    <section className="panel pe-approval" aria-label="Approval">
      <div className="panel-head"><h2>Awaiting approval</h2>
        <span className="meta">revision {p.revision} by {(p.draft_authors ?? [p.author]).map((a, i) => <span key={a}>{i ? ", " : ""}<code>{a}</code></span>)}{p.approved_revision
          ? <> · revision {p.approved_revision} (approved by <code>{p.approved_by}</code>) stays in force until then</>
          : " · nothing is in force until then"}</span></div>
      <div className="panel-body">
        {large && <p className="pe-small">Management confirms it (<code>policy.approve_large</code>): {p.approval!.reasons.join(", ")}.</p>}
        {refused && <p className="error-line">Above the site's ceiling ({p.approval!.reasons.join("; ")}): it must be edited first.</p>}
        <p className="muted pe-small">The change to review, from the revision in force to this draft:</p>
        <pre className="pe-code pe-diff" aria-label="Change to review">{(p.diff ?? "").split("\n").map((l, i) => (
          <div key={i} className={l.startsWith("+") && !l.startsWith("+++") ? "add" : l.startsWith("-") && !l.startsWith("---") ? "del" : ""}>{l || " "}</div>))}</pre>
        <div className="form-row" style={{ marginTop: 10 }}>
          {mayApprove && !own && <button className="btn" type="button" onClick={approve} disabled={busy}>{busy ? "Approving…" : `Approve revision ${p.revision}`}</button>}
          {mayApprove && own && <span className="muted">{p.draft_authors === null
            ? "Who wrote this change cannot be established, so it cannot be approved."
            : "You wrote part of this change: another person must approve it."}</span>}
          {!mayApprove && !refused && <span className="muted">Approving needs the <code>{large ? "policy.approve_large" : "policy.approve"}</code> permission.</span>}
        </div>
        {msg && <p className={msg.ok ? "" : "error-line"}>{msg.text}</p>}
      </div>
    </section>
  );
}

// ---- impact preview (doc/policy-editor.md, "Impact preview") -------------

const pct = (n: number, of: number) => (of ? `${((100 * n) / of).toLocaleString(undefined, { maximumFractionDigits: 1 })} %` : "–");

function Amount({ low, high, noun = "files" }: { low: { entries: number; bytes: number }; high: { entries: number; bytes: number }; noun?: string }) {
  return low.entries === high.entries && low.bytes === high.bytes
    ? <><b className="num">{int(low.entries)}</b> {noun} · <b className="num">{bytes(low.bytes)}</b></>
    : <>between <b className="num">{int(low.entries)}</b> and <b className="num">{int(high.entries)}</b> {noun} ·{" "}
        <b className="num">{bytes(low.bytes)}</b>–<b className="num">{bytes(high.bytes)}</b></>;
}

function ImpactPanel({ impact, doc, mayEdit, noun, ptypeScope = null }: { impact: PeImpact | null; doc: PeDoc; mayEdit: boolean; noun: string;
  ptypeScope?: string | null }) {
  const [sample, setSample] = useState<PeSample | null>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  useEffect(() => { setSample(null); setErr(""); }, [doc]);       // a sample is for one version of the form
  const run = () => {
    setBusy(true); setErr("");
    api.peSample(clean(doc)).then(setSample).catch((e) => setErr(String(e.message ?? e))).finally(() => setBusy(false));
  };
  return (
    <section className="panel" aria-label="Impact">
      <div className="panel-head"><h2>Impact</h2>
        {impact?.available && <span className="meta">as of the collector run {ago(now() - impact.as_of)}</span>}</div>
      <div className="panel-body pe-results">
        {!impact ? <p className="muted">Fix the form to see what it selects.</p>
          : !impact.available ? <p className="muted">{impact.reason}</p> : (
          <>
            <p className="pe-impact"><Amount low={impact.low} high={impact.high} noun={noun} /></p>
            {impact.scope.exact
              ? <p className="muted pe-small">{impact.exact ? "Exact" : "A range"}, out of {int(impact.scope.entries)} {noun} in the policy's scope
                  ({impact.exact ? pct(impact.low.entries, impact.scope.entries) : `${pct(impact.low.entries, impact.scope.entries)} to ${pct(impact.high.entries, impact.scope.entries)}`}).</p>
              : <p className="muted pe-small">A range: the histogram counts all {int(impact.scope.entries)} {noun} of this kind, and cannot tell
                  which of them the policy's scope keeps (for example, only empty ones). Count by sampling for the real figure.</p>}
            {!impact.exact && impact.unevaluated.length === 0 && impact.scope.exact &&
              <p className="muted pe-small">Some thresholds fall between the histogram's bands.</p>}
            {(() => {
              // the type's own unknown scope (e.g. HSM status) is beyond the sample too
              const scopeOnly = ptypeScope ? impact.unevaluated.filter((u) => u !== ptypeScope) : impact.unevaluated;
              return <>
                {scopeOnly.length > 0 && <p className="note pe-small">Not in the histogram: {scopeOnly.join(", ")}. Count by sampling to include them.</p>}
                {ptypeScope && impact.unevaluated.includes(ptypeScope) &&
                  <p className="muted pe-small">Unknown to the preview, sampling included: {ptypeScope}. The engine's own count is the reference.</p>}
              </>;
            })()}
            {impact.truncated_lists > 0 && <p className="muted pe-small">{int(impact.truncated_lists)} entries have fileclass lists too long to read here; they widen the range.</p>}
            {impact.rules.length > 1 && (
              <table className="data-table">
                <thead><tr><th>Rule</th><th>{noun[0].toUpperCase() + noun.slice(1)}</th><th>Size</th></tr></thead>
                <tbody>{impact.rules.map((r) => (
                  <tr key={r.rule}><td><code>{r.rule}</code></td>
                    <td>{r.low.entries === r.high.entries ? int(r.low.entries) : `${int(r.low.entries)}–${int(r.high.entries)}`}</td>
                    <td>{r.low.bytes === r.high.bytes ? bytes(r.low.bytes) : `${bytes(r.low.bytes)}–${bytes(r.high.bytes)}`}</td></tr>))}</tbody>
              </table>)}
          </>)}
        {mayEdit && impact?.available && (
          <div className="pe-sample">
            <button className="btn btn-ghost pe-small-btn" type="button" onClick={run} disabled={busy}>{busy ? "Sampling…" : "Count by sampling"}</button>
            {sample && (sample.exact
              ? <p><Amount low={sample.low} high={sample.high} noun={noun} /> <span className="muted pe-small">· every entry read ({int(sample.rows)}), {sample.seconds} s</span></p>
              : <p>≈ <Amount low={sample.low} high={sample.high} noun={noun} /> <span className="muted pe-small">± {int(sample.margin.entries)} {noun}, ± {bytes(sample.margin.bytes)} (95 %) ·
                  sample of {int(sample.rows)} entries in {sample.strata} parts, {sample.seconds} s</span></p>)}
            {sample && sample.unevaluated.filter((u) => u !== ptypeScope).length > 0 &&
              <p className="muted pe-small">Not evaluated by the sample: {sample.unevaluated.filter((u) => u !== ptypeScope).join(", ")}.</p>}
            {err && <p className="error-line pe-small">{err}</p>}
          </div>)}
        <p className="muted pe-small">Estimates. The engine's own count (<code>lux-report --status-info</code>, or a log-only run) is the reference.</p>
      </div>
    </section>
  );
}

function History({ p }: { p: PePolicy }) {
  // newest first; stop at the latest create/adopt (an earlier policy may have had this name)
  const start = p.history.findIndex((h) => h.action === "create" || h.action === "adopt");
  const rows = start < 0 ? p.history : p.history.slice(0, start + 1);
  return (
    <section className="panel" aria-label="History">
      <div className="panel-head"><h2>History</h2><span className="meta">revision {p.revision}</span></div>
      <div className="panel-body" style={{ overflowX: "auto" }}>
        <table className="data-table">
          <thead><tr><th>Rev.</th><th>Change</th><th>By</th><th>When</th></tr></thead>
          <tbody>{rows.map((h, i) => (
            <tr key={i}><td className="num">{h.revision}</td><td>{h.action}</td><td><code>{h.by}</code></td>
              <td>{new Date(h.at * 1000).toLocaleString()}</td></tr>))}</tbody>
        </table>
      </div>
    </section>
  );
}
