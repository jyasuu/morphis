/**
 * Client-safe types/helpers for the write-approvals admin UI.
 * Mirrors the backend `ChangeRequest` JSON (src/approvals.rs); protected
 * columns are already redacted server-side before this data arrives.
 */

export const CHANGE_REQUEST_STATUSES = [
  "pending",
  "approved",
  "applied",
  "rejected",
  "expired",
  "failed",
] as const;

export type ChangeRequestStatus = (typeof CHANGE_REQUEST_STATUSES)[number];

export interface ChangeRequest {
  id: string;
  table_name: string;
  operation: string;
  pk: Record<string, unknown>;
  changes: Record<string, unknown>;
  before_row: Record<string, unknown> | null;
  after_row: Record<string, unknown> | null;
  proposer: string;
  reason: string | null;
  status: string;
  approver: string | null;
  error: string | null;
  created_at: string;
  expires_at: string;
  decided_at: string | null;
  applied_at: string | null;
}

export interface DiffRow {
  field: string;
  before: unknown;
  after: unknown;
  changed: boolean;
}

/** Per-field before/after rows; create has no before, delete no after. */
export function diffRows(req: ChangeRequest): DiffRow[] {
  const before = req.before_row ?? {};
  const after = req.after_row ?? {};
  const fields = [...new Set([...Object.keys(before), ...Object.keys(after)])].sort();
  return fields.map((field) => ({
    field,
    before: before[field],
    after: after[field],
    changed: JSON.stringify(before[field]) !== JSON.stringify(after[field]),
  }));
}

export function formatValue(value: unknown): string {
  if (value === undefined) return "—";
  if (value === null) return "null";
  if (typeof value === "string") return value;
  return JSON.stringify(value);
}

/** Backend timestamps are Postgres text ("2026-12-19 03:53:00+00"). */
export function formatTime(value: string | null): string {
  if (!value) return "—";
  const parsed = new Date(value.replace(" ", "T"));
  return Number.isNaN(parsed.getTime()) ? value : parsed.toLocaleString();
}
