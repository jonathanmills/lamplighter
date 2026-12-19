// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2026 Jonathan Mills
// Typed client for the back end's /api/v1. Same origin, cookie session.

export interface Me {
  uid: string;
  name: string;
  mail: string | null;
  uid_number: number | null;
  gid_number: number | null;
  groups: string[];
  roles: string[];
  permissions: string[];
  login_method: "oidc" | "ldap";
  version: string;
  release_url: string | null;   // null: a development build
}

export interface Status {
  filesystem: string | null;
  now: number;
  last_scan: {
    status?: string; started?: number; ended?: number; age_seconds?: number;
    entries?: number; errors?: number; timeouts?: number; interval_seconds?: number;
  };
  changelog?: { last_read?: number; last_cleared?: number; backlog_records?: number };
}

export interface UsageSummary {
  by_type: Record<string, { entries: number; bytes: number }>;
  top_users: { user: string; entries: number; bytes: number }[];
  file_sizes: { bucket: string; files: number }[];
}

export interface AgeBand { band: number; label: string; files: number; bytes: number }
export interface AgeBands { run_id: number; as_of: number; basis: "access" | "modify"; bands: AgeBand[] }

export interface ColdOwner {
  user: string; name: string | null; mail: string | null;
  cold_bytes: number; cold_files: number; total_bytes: number; oldest_band: number;
}
export interface ColdOwners { run_id: number; as_of: number; min_band: number; owners: ColdOwner[] }
export type ColdAge = "90d" | "1y" | "3y";

export interface OwnerUsage {
  files: number; dirs: number; entries: number; bytes: number; small_files: number;
  change_bytes: number | null;
}
export interface UserRow extends OwnerUsage { user: string; name: string | null; mail: string | null }
export interface GroupRow extends OwnerUsage { group: string; description: string | null; members: number | null; users: number }
export interface UsersList { scope: "all" | "self"; snapshot_as_of: number | null; filesystem_bytes: number; users: UserRow[] }
export interface GroupsList { snapshot_as_of: number | null; filesystem_bytes: number; groups: GroupRow[] }
export interface UserDetail {
  user: string; name: string | null; mail: string | null; uid_number: number | null;
  files: number; dirs: number; entries: number; bytes: number; small_files: number;
  filesystem_bytes: number;
  file_sizes: { bucket: string; files: number }[];
  groups: { group: string; entries: number; bytes: number }[];
  history: { at: number; bytes: number; entries: number }[];
  age: { as_of: number; bands: AgeBand[] } | null;
}

export interface DirConfig {
  ldap: {
    servers: string[]; starttls: boolean; ca_file: string | null; allow_insecure: boolean;
    bind_dn: string; bind_password_file: string; directory_type: string;
    timeout_seconds: number; cache_ttl_seconds: number;
    users: Record<string, string>; groups: { base_dn: string; scope: string; filter: string; membership: string; nested: boolean };
  };
  login: { oidc: { issuer: string; client_id: string; username_claim: string } | null; ldap_bind: boolean; session_hours: number };
}
export interface DirStep { step: string; ok: boolean; ms: number; detail: string }
export interface DirTest { ok: boolean; servers: { server: string; ok: boolean; steps: DirStep[] }[] }
export interface DirLookup {
  uid: string; dn: string; name: string; mail: string | null; uid_number: number | null; gid_number: number | null;
  groups: { group: string; roles: string[]; via: string | null }[];
  roles: string[]; permissions: string[]; can_sign_in: boolean;
}
export interface DirMapping { group: string; roles: string[]; via: string; exists: boolean; members: number }

export interface AuditItem { id: number; at: number; event: string; outcome: string; user: string | null; client: string | null; details: Record<string, unknown> }
export interface AuditPage { events: string[]; more: boolean; items: AuditItem[] }
export interface AccessInfo {
  permissions: { name: string; text: string }[];
  roles: { name: string; permissions: string[] }[];
  groups: { group: string; roles: string[]; via: string; members: string[] | null }[];
}

export interface DirTotals {
  id: string; name: string; path: string; depth: number; owner: string | null; top_owner: string | null;
  top_owner_bytes: number; subdirs: number; files: number; bytes: number;
  newest_access: number | null; oldest_access: number | null; cold_1y_bytes: number; cold_3y_bytes: number;
}
export interface LiveDir { id: string; name: string; owner: string | null; newest_access: number | null; live: true }
export interface BrowseResult {
  as_of: number; depth_limit: number;
  scope: "all" | "own";   // own: only the signed-in person's data (paths.view_own)
  dir: { id: string; path: string; depth: number; totals: DirTotals | null };
  ancestors: { id: string; name: string; depth: number }[];
  subdirs: (DirTotals | LiveDir)[];
  files: { count: number; shown: number; items: { name: string; owner: string | null; size: number; last_access: number | null; last_mod: number | null }[] };
}

export class ApiError extends Error {
  constructor(public status: number, message: string) { super(message); }
}

async function get<T>(path: string, init?: RequestInit): Promise<T> {
  const r = await fetch("/api/v1" + path, { credentials: "same-origin", headers: { Accept: "application/json" }, ...init });
  if (r.status === 401) {
    window.location.assign("/auth/login");
    throw new ApiError(401, "Not signed in.");
  }
  if (!r.ok) {
    let detail = r.statusText;
    try { detail = (await r.json()).detail ?? detail; } catch { /* not JSON */ }
    throw new ApiError(r.status, detail);
  }
  return r.json() as Promise<T>;
}

/** Send JSON (POST, PUT, DELETE); the browser adds the Origin header the
 *  server's CSRF check needs. */
const send = <T,>(method: string, path: string, body?: unknown) =>
  get<T>(path, { method, headers: { Accept: "application/json", "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body) });

export type Schedule = "manual" | "hourly" | "daily" | "weekly";
export interface ReportParam { name: string; label: string; kind: "choice" | "int" | "text"; default: string | number | null;
  choices: string[]; min: number | null; max: number | null }
export interface ReportSources { email: boolean; max_keep_runs: number; may_manage: boolean;
  sources: { key: string; title: string; params: ReportParam[] }[] }
export interface ReportChart { value: string; stack_by: string | null; top: number }
export interface ReportDef { name: string; source: string; params: Record<string, string | number | null>;
  schedule: Schedule; keep_runs: number; recipients: string[]; chart: ReportChart | null }
export interface ReportRunSummary { id: number; started_at: number; status: "ok" | "error" | "denied"; rows: number;
  message: string | null; seconds: number | null; trigger?: string }
export interface ReportRow extends ReportDef { id: number; owner: string; source_title: string; last_run_at: number | null;
  last_run: ReportRunSummary | null }
export interface ReportTable { run_id: number; started_at: number; columns: string[]; rows: Record<string, unknown>[] }
export interface StackedSeries { times: number[]; series: { name: string; values: number[] }[] }
export interface ReportDetail extends ReportRow { runs: ReportRunSummary[]; latest: ReportTable | null;
  series: (StackedSeries & { value: string; stack_by: string | null }) | null }

export interface PolicyCounts {
  run_id: number; as_of: number;
  filesystem: { entries: number; bytes: number };
  /** "" is the entries that match no fileclass. */
  fileclasses: Record<string, { entries: number; bytes: number; statuses: Record<string, Record<string, number>> }>;
  /** status value "" = never set by that policy */
  policies: Record<string, { field: string; statuses: Record<string, { entries: number; bytes: number }> }>;
}

export interface SearchResult {
  dir: { id: string; path: string };
  criteria: Record<string, string | number>;
  results: { path: string; type: string; owner: string; group: string; size: number; last_access: number | null; last_mod: number | null }[];
  complete: boolean; stopped: "result limit" | "directory limit" | "time limit" | null;
  directories_searched: number; elapsed_seconds: number;
  method: "walk" | "index"; index: string | null; entries_examined: number | null;
  limits: { directories: number; results: number; seconds: number };
}

export type ActivityWindow = "15m" | "1h" | "6h" | "24h";
export type ActivitySort = "md" | "io";
export interface JobFigures {
  md_ops: number; read_bytes: number; write_bytes: number; read_ops: number; write_ops: number; other_ops: number;
}
export interface ActivityJob extends JobFigures {
  job_id: string; targets: number; top_ops: [string, number][];
  parts: { process?: string; uid?: string; host?: string };
  user: string | null; name: string | null; details: Record<string, unknown>;
}
export interface JobstatsSource {
  source: string; last_snapshot: number | null; age_seconds: number | null; stale: boolean;
  targets: string[]; jobs: number; error: string | null;
}
export interface Activity {
  window: ActivityWindow;
  jobstats: { configured: false } | {
    configured: true; source: "spool" | "prometheus"; job_details: string; sources: JobstatsSource[];
    window: number; step: number; now: number; as_of: number | null; totals: JobFigures;
    jobs: ActivityJob[]; targets: (JobFigures & { target: string; jobs: number })[];
    series: (JobFigures & { t: number })[];
  };
  robinhood: {
    changelog?: Status["changelog"]; last_scan?: Status["last_scan"];
    recent: { as_of: number; band: string; owners: { user: string; name: string | null; files: number; bytes: number }[] } | null;
  };
}

// ---- Policy Editor (policyeditor_api.py; doc/policy-editor.md) ----------
export type PeKind = "size" | "duration" | "int" | "pattern" | "name" | "type";
export interface PeAttribute { name: string; kind: PeKind; label: string; ops: string[]; lustre: boolean; advanced: boolean }
export interface PeType { key: string; title: string; description: string; destructive: boolean; action: string; noun: string;
  volume_limit: boolean; changes_schema: boolean; lustre: boolean; archive_id: boolean; scope_unknown: string | null;
  sort_attrs: string[]; triggers: string[]; attributes: string[] }
export interface PeSchema {
  schema_version: number; types: PeType[]; attributes: PeAttribute[]; entry_types: string[];
  duration_units: string[]; size_units: string[];
  patterns: { policy_id: string; rule: string; fileclass: string; string: string };
  limits: { rules: number; triggers: number; conditions: number; depth: number };
  approval_rules?: { peer_approval: boolean; peer_max_count_per_day: number; peer_max_volume_per_day: number;
    max_count: number | null; max_volume: number | null };
  fileclasses: { name: string; entries: number; bytes: number }[]; fileclasses_as_of: number | null;
  maintenance: string[];
  editor: { write_enabled: boolean; fs_name: string; db_name: string; managed_dir: string; index_include: string };
}
export interface PeCondition { attr: string; op: string; value: string | number }
export interface PeGroup { match: "all" | "any"; items: (PeCondition | PeGroup)[] }
export interface PeRule { name: string; fileclasses: string[]; condition: PeGroup }
export interface PeTrigger { kind: string; check_interval: string; high_pct?: number | null; low_pct?: number | null }
export interface PeParams { archive_id?: number | null; nb_threads?: number | null; max_action_count?: number | null;
  max_action_volume?: string | null; lru_sort_attr?: string | null }
export interface PeDoc { schema_version?: number; id: string; type: string; description: string; enabled: boolean;
  rules: PeRule[]; triggers: PeTrigger[]; params: PeParams }
export interface PeFieldError { field: string | null; message: string }
export interface PeCheckError { message: string; line: number | null; field: string | null; file: string | null }
export interface PeCheck { ok: boolean; available: boolean; errors: PeCheckError[] }
// Who approves a destructive policy: any approver ("peer"), or management ("management": policy.approve_large)
export interface PeLevel { level: "none" | "peer" | "management" | "refused"; reasons: string[] }
export interface PePreview { valid: boolean; errors: PeFieldError[]; text: string | null; summary: string | null; check: PeCheck | null;
  approval?: PeLevel }
export interface PeAction { kind: string; target: string; reason: string; done: boolean; error: string | null; moved_to: string | null }
export interface PeFiles { written: boolean; reason: string | null; actions?: PeAction[]; restart_required?: boolean }
export interface PeSaved extends PePreview { saved: boolean; revision?: number; files?: PeFiles; pending_approval?: boolean;
  approved_revision?: number | null }
export interface PeApproval { destructive: boolean; pending_approval: boolean; author: string; approval: PeLevel | null;
  approved_revision: number | null; approved_by: string | null; approved_at: number | null;
  /** types that add columns to Robinhood's database (checksum, archive) */
  changes_schema: boolean; schema: "ready" | "staged" | "pending" | "unknown" | null }
export interface PeListItem extends PeApproval { id: string; type: string; description: string; enabled: boolean; revision: number;
  modified_at: number; modified_by: string; summary: string | null; problems: string[] }
export interface PeReport { mode: "report" | "apply"; at: number; status: string; message: string; actions: PeAction[];
  invalid: Record<string, string[]>; identity_mismatch: { id: string; fs_name: string; db_name: string }[];
  adoptable: string[]; restart_required: boolean; pruned: string[]; protected: string[] }
export interface PePolicy extends PeApproval { id: string; revision: number; doc: PeDoc; modified_at: number; modified_by: string; diff?: string;
  draft_authors?: string[] | null; maintenance: string[];
  errors: PeFieldError[]; text: string | null; summary: string | null;
  history: { revision: number; action: string; at: number; by: string }[] }

/** Policies in the site's own configuration files, read-only. deletes,
 *  command (it may do anything), acts, or idle (no rule does anything) */
export interface PeBlock { at: { file: string | null; line: number }; text: string }
export interface PeConfigured { name: string; at: PeBlock["at"]; summary: string; effect: "deletes" | "command" | "acts" | "idle";
  blocks: PeBlock[] }
export type PeConfiguredList = { available: false; errors: PeCheckError[] } |
  { available: true; as_of: number; policies: PeConfigured[]; warnings: string[] };

export interface PeAmount { entries: number; bytes: number }
export type PeImpact = { available: false; reason: string } | {
  available: true; run_id: number; as_of: number; total_entries: number;
  low: PeAmount; high: PeAmount; exact: boolean; scope: PeAmount & { exact: boolean };
  rules: { rule: string; low: PeAmount; high: PeAmount }[]; unevaluated: string[]; truncated_lists: number;
};
export interface PeSample { run_id: number; as_of: number; rows: number; strata: number; exact: boolean; seconds: number;
  low: PeAmount; high: PeAmount; margin: PeAmount; unevaluated: string[]; total_entries: number }

/** A delete or a change of type that would drop Robinhood columns: it must
 *  be confirmed (policy.reconcile), and comes with the maintenance steps. */
export class PeSchemaChange extends Error {
  constructor(message: string, public maintenance: string[]) { super(message); }
}

/** A save refused with 422 carries the preview (or the schema errors). */
export class PeRejected extends Error {
  constructor(public body: PeSaved & { detail: string }) { super(body.detail); }
}
async function peSend(method: string, path: string, body: unknown): Promise<PeSaved> {
  const r = await fetch("/api/v1/policy-editor" + path, { method, credentials: "same-origin",
    headers: { Accept: "application/json", "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body) });
  if (r.status === 401) {
    window.location.assign("/auth/login");
    throw new ApiError(401, "Not signed in.");
  }
  if (r.status === 409) {
    const b = await r.json().catch(() => ({}));
    if (b.code === "schema-change") throw new PeSchemaChange(b.detail, b.maintenance ?? []);
    throw new ApiError(409, b.detail ?? r.statusText);
  }
  if (r.status === 422) {
    const b = await r.json();
    throw new PeRejected({ saved: false, valid: false, text: null, summary: null, check: null, errors: [], ...b });
  }
  if (!r.ok) {
    let detail = r.statusText;
    try { detail = (await r.json()).detail ?? detail; } catch { /* not JSON */ }
    throw new ApiError(r.status, detail);
  }
  return r.json();
}

export const api = {
  me: () => get<Me>("/me"),
  status: () => get<Status>("/status"),
  usage: () => get<UsageSummary>("/usage/summary"),
  age: (basis: "access" | "modify" = "access") => get<AgeBands>(`/usage/age?basis=${basis}`),
  users: () => get<UsersList>("/usage/users"),
  groups: () => get<GroupsList>("/usage/groups"),
  user: (uid: string) => get<UserDetail>(`/usage/users/${encodeURIComponent(uid)}`),
  dirConfig: () => get<DirConfig>("/admin/directory/config"),
  dirTest: () => get<DirTest>("/admin/directory/test", { method: "POST" }),
  dirLookup: (user: string) => get<DirLookup>(`/admin/directory/lookup?user=${encodeURIComponent(user)}`),
  dirMappings: () => get<{ mappings: DirMapping[] }>("/admin/directory/mappings"),
  audit: (q: Record<string, string>) => get<AuditPage>("/admin/audit?" + new URLSearchParams(q).toString()),
  access: () => get<AccessInfo>("/admin/access"),
  browse: (dir?: string) => get<BrowseResult>("/browse" + (dir ? `?dir=${encodeURIComponent(dir)}` : "")),
  coldDirs: (olderThan: "1y" | "3y") => get<{ as_of: number; directories: DirTotals[] }>(`/cold/directories?older_than=${olderThan}`),
  coldOwners: (olderThan: ColdAge) => get<ColdOwners>(`/cold/owners?older_than=${olderThan}`),
  coldCsvUrl: (olderThan: ColdAge) => `/api/v1/cold/owners.csv?older_than=${olderThan}`,
  policies: () => get<PolicyCounts>("/policies"),
  search: (query: string) => get<SearchResult>(`/search?${query}`),
  searchCsvUrl: (query: string) => `/api/v1/search.csv?${query}`,
  activity: (window: ActivityWindow, sort: ActivitySort) => get<Activity>(`/activity?window=${window}&sort=${sort}`),
  usageHistory: (by: "users" | "groups") => get<StackedSeries & { by: string }>(`/usage/history?by=${by}`),
  reportSources: () => get<ReportSources>("/reports/sources"),
  reports: () => get<{ may_manage: boolean; reports: ReportRow[] }>("/reports"),
  report: (id: number) => get<ReportDetail>(`/reports/${id}`),
  reportRun: (id: number, run: number) => get<ReportTable>(`/reports/${id}/runs/${run}`),
  createReport: (d: ReportDef) => send<{ id: number }>("POST", "/reports", d),
  updateReport: (id: number, d: ReportDef) => send<{ id: number }>("PUT", `/reports/${id}`, d),
  deleteReport: (id: number) => send<{ deleted: number }>("DELETE", `/reports/${id}`),
  runReport: (id: number) => send<ReportRunSummary>("POST", `/reports/${id}/run`),
  peSchema: () => get<PeSchema>("/policy-editor/schema"),
  pePolicies: () => get<{ policies: PeListItem[]; write_enabled: boolean; restart_required: boolean }>("/policy-editor/policies"),
  peConfigured: () => get<PeConfiguredList>("/policy-editor/configured"),
  pePolicy: (id: string) => get<PePolicy>(`/policy-editor/policies/${encodeURIComponent(id)}`),
  pePreview: (doc: PeDoc, tier2 = true) => send<PePreview>("POST", "/policy-editor/preview", { doc, tier2 }),
  peCreate: (doc: PeDoc) => peSend("POST", "/policies", { doc }),
  peUpdate: (doc: PeDoc, revision: number, confirm_schema_change = false) =>
    peSend("PUT", `/policies/${encodeURIComponent(doc.id)}`, { doc, revision, confirm_schema_change }),
  peDelete: (id: string, revision: number, confirm_schema_change = false) =>
    peSend("DELETE", `/policies/${encodeURIComponent(id)}?revision=${revision}&confirm_schema_change=${confirm_schema_change}`,
      undefined) as unknown as Promise<{ deleted: boolean; files: PeFiles }>,
  peStageSchema: (id: string, staged: boolean, confirm: string) =>
    send<{ staged: boolean; files: PeFiles; maintenance: string[] }>("POST",
      `/policy-editor/policies/${encodeURIComponent(id)}/schema`, { staged, confirm }),
  peImpact: (doc: PeDoc) => send<PeImpact>("POST", "/policy-editor/impact", { doc }),
  peStoredImpact: (id: string) => get<PeImpact>(`/policy-editor/policies/${encodeURIComponent(id)}/impact`),
  peSample: (doc: PeDoc) => send<PeSample>("POST", "/policy-editor/impact/sample", { doc }),
  peApprove: (id: string, revision: number) =>
    send<{ approved: boolean; revision: number; files: PeFiles }>("POST", `/policy-editor/policies/${encodeURIComponent(id)}/approve`, { revision }),
  peReport: () => get<{ report: PeReport | null }>("/policy-editor/reconcile"),
  peReconcile: (apply: boolean, adopt = false) => send<{ report: PeReport }>("POST", "/policy-editor/reconcile", { apply, adopt }),
  peConfirmIdentity: (fs_name: string, db_name: string) =>
    send<{ updated: number }>("POST", "/policy-editor/confirm-identity", { fs_name, db_name }),
};

/** The collector's six age bands, grouped into the four shown in charts
 *  (the validated four-step ordinal ramp). */
export const DISPLAY_BANDS: { label: string; bands: number[] }[] = [
  { label: "< 30 days", bands: [0, 1] },
  { label: "30 days – 1 year", bands: [2, 3] },
  { label: "1–3 years", bands: [4] },
  { label: "> 3 years", bands: [5] },
];

export function toDisplayBands(bands: AgeBand[]) {
  return DISPLAY_BANDS.map((d) => {
    const mine = bands.filter((b) => d.bands.includes(b.band));
    return { label: d.label, files: mine.reduce((a, b) => a + b.files, 0), bytes: mine.reduce((a, b) => a + b.bytes, 0) };
  });
}
