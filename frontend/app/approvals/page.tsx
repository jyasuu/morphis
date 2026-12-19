"use client";

import { useCallback, useEffect, useState } from "react";
import {
  CHANGE_REQUEST_STATUSES,
  diffRows,
  formatTime,
  formatValue,
  type ChangeRequest,
} from "@/lib/approvals";
import { StatusBadge } from "@/components/status-badge";
import { EmptyState } from "@/components/empty-state";
import { Skeleton } from "@/components/skeleton";
import { useConfirm } from "@/components/confirm-dialog";
import { showToast } from "@/components/toast";
import { useT } from "@/lib/i18n";

/**
 * Write-approvals review page.
 *
 * Data comes from /api/approvals (server-side proxy that forwards the
 * session identity; the backend enforces enabled/identity/approver-role/
 * row-filter visibility). All proposer-controlled strings (reason, diff
 * values, proposer) render as React text nodes — never raw HTML.
 *
 * Fail-closed states: unauthenticated / forbidden / approvals-disabled /
 * backend-unreachable each render an explanation and no request data.
 */

type LoadState =
  | { kind: "loading" }
  | { kind: "ok"; requests: ChangeRequest[] }
  | { kind: "disabled" }
  | { kind: "unauthorized" }
  | { kind: "forbidden"; message: string }
  | { kind: "error"; message: string };

const STATUS_COLORS: Record<string, string> = {
  pending: "bg-amber-100 text-amber-700 border-amber-300",
  approved: "bg-blue-100 text-blue-700 border-blue-300",
  applied: "bg-emerald-100 text-emerald-700 border-emerald-300",
  rejected: "bg-red-100 text-red-700 border-red-300",
  expired: "bg-[var(--muted)] text-[var(--text-secondary)] border-[var(--border)]",
  failed: "bg-red-100 text-red-700 border-red-300",
};

export default function ApprovalsPage() {
  const t = useT();
  const { confirm, dialog } = useConfirm();
  const [filter, setFilter] = useState<string>("pending");
  const [state, setState] = useState<LoadState>({ kind: "loading" });
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);

  const fetchState = useCallback(
    async (status: string): Promise<LoadState> => {
      let res: Response;
      try {
        res = await fetch(
          status ? `/api/approvals?status=${encodeURIComponent(status)}` : "/api/approvals",
          { cache: "no-store" },
        );
      } catch {
        return { kind: "error", message: t("approvals.unreachable") };
      }
      const data: unknown = await res.json().catch(() => null);
      if (res.ok && Array.isArray(data)) {
        return { kind: "ok", requests: data as ChangeRequest[] };
      }
      const body = (data ?? {}) as { error?: string; code?: string };
      if (body.code === "approvals_disabled") return { kind: "disabled" };
      if (res.status === 401 || body.code === "unauthenticated") {
        return { kind: "unauthorized" };
      }
      if (res.status === 403) {
        return { kind: "forbidden", message: body.error ?? "" };
      }
      if (res.status === 502) {
        return { kind: "error", message: t("approvals.unreachable") };
      }
      return { kind: "error", message: body.error ?? t("approvals.loadFailed") };
    },
    // t identity changes every render; locale is the meaningful dependency.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [t.locale],
  );

  const load = useCallback(
    (status: string) => {
      void fetchState(status).then(setState);
    },
    [fetchState],
  );

  useEffect(() => {
    let cancelled = false;
    void fetchState(filter).then((next) => {
      if (!cancelled) setState(next);
    });
    return () => {
      cancelled = true;
    };
  }, [filter, fetchState]);

  const requests = state.kind === "ok" ? state.requests : [];
  const selected = requests.find((r) => r.id === selectedId) ?? null;

  async function act(req: ChangeRequest, action: "approve" | "reject") {
    const ok = await confirm(
      t(action === "approve" ? "approvals.approveTitle" : "approvals.rejectTitle"),
      t(action === "approve" ? "approvals.approveMessage" : "approvals.rejectMessage", {
        table: req.table_name,
        operation: req.operation,
      }),
      t(action === "approve" ? "approvals.approve" : "approvals.reject"),
      t("confirm.cancel"),
      action === "reject",
    );
    if (!ok) return;
    setBusyId(req.id);
    setActionError(null);
    try {
      const res = await fetch(`/api/approvals/${req.id}/${action}`, {
        method: "POST",
        headers: { "x-morphis-request": "1" },
      });
      const data: unknown = await res.json().catch(() => null);
      if (!res.ok) {
        const body = (data ?? {}) as { error?: string };
        setActionError(
          t("approvals.actionFailed", { msg: body.error ?? String(res.status) }),
        );
      } else {
        showToast(
          t(action === "approve" ? "approvals.approved" : "approvals.rejected"),
        );
        setSelectedId(null);
      }
    } catch {
      setActionError(t("approvals.actionFailed", { msg: t("approvals.unreachable") }));
    } finally {
      setBusyId(null);
      load(filter);
    }
  }

  const statusLabel = (status: string) => {
    const label = t(`approvals.statuses.${status}`);
    return label === `approvals.statuses.${status}` ? status : label;
  };

  return (
    <div>
      {dialog}
      <div className="flex items-start justify-between gap-4 mb-1">
        <h1 className="text-2xl font-semibold">{t("approvals.title")}</h1>
        <button
          onClick={() => {
            setState({ kind: "loading" });
            setActionError(null);
            load(filter);
          }}
          className="px-3 py-1.5 text-sm rounded-lg border border-[var(--border)] text-[var(--text-secondary)] hover:bg-[var(--muted)] transition-colors shrink-0"
        >
          {t("approvals.refresh")}
        </button>
      </div>
      <p className="text-sm text-[var(--text-muted)] mb-5">{t("approvals.subtitle")}</p>

      <div className="flex flex-wrap gap-1.5 mb-5" role="tablist" aria-label={t("approvals.colStatus")}>
        {["", ...CHANGE_REQUEST_STATUSES].map((status) => (
          <button
            key={status || "all"}
            role="tab"
            aria-selected={filter === status}
            onClick={() => {
              setFilter(status);
              setSelectedId(null);
              setState({ kind: "loading" });
              setActionError(null);
            }}
            className={`px-3 py-1.5 text-sm rounded-lg border transition-colors ${
              filter === status
                ? "bg-[#0d9488]/10 text-[#0d9488] border-[#0d9488]/30 font-medium"
                : "border-[var(--border)] text-[var(--text-secondary)] hover:bg-[var(--muted)]"
            }`}
          >
            {status ? statusLabel(status) : t("approvals.all")}
          </button>
        ))}
      </div>

      {actionError && (
        <div className="mb-4 rounded-lg border border-red-300 bg-red-50 px-4 py-3 text-sm text-red-700">
          {actionError}
        </div>
      )}

      {state.kind === "loading" && (
        <div className="space-y-2">
          {Array.from({ length: 4 }).map((_, i) => (
            <Skeleton key={i} className="h-12 w-full" />
          ))}
        </div>
      )}

      {state.kind === "disabled" && (
        <EmptyState
          title={t("approvals.disabled")}
          description={t("approvals.disabledHint")}
        />
      )}
      {state.kind === "unauthorized" && (
        <EmptyState
          title={t("approvals.unauthorized")}
          description={t("approvals.unauthorizedHint")}
        />
      )}
      {state.kind === "forbidden" && (
        <EmptyState
          title={t("approvals.forbidden")}
          description={state.message || t("approvals.forbiddenHint")}
        />
      )}
      {state.kind === "error" && (
        <div className="text-center py-12">
          <p className="text-sm font-medium text-[var(--text-secondary)]">{state.message}</p>
          <button
            onClick={() => {
              setState({ kind: "loading" });
              load(filter);
            }}
            className="mt-3 px-3 py-1.5 text-sm rounded-lg border border-[var(--border)] text-[var(--text-secondary)] hover:bg-[var(--muted)] transition-colors"
          >
            {t("approvals.retry")}
          </button>
        </div>
      )}

      {state.kind === "ok" && requests.length === 0 && (
        <EmptyState title={t("approvals.empty")} description={t("approvals.emptyHint")} />
      )}

      {state.kind === "ok" && requests.length > 0 && (
        <div className="overflow-x-auto border border-[var(--border)] rounded-xl bg-[var(--surface)] shadow-sm">
          <table className="w-full text-sm">
            <thead>
              <tr className="border-b border-[var(--border)] text-left text-[var(--text-muted)]">
                <th className="px-4 py-2.5 font-medium">{t("approvals.colStatus")}</th>
                <th className="px-4 py-2.5 font-medium">{t("approvals.colTableOp")}</th>
                <th className="px-4 py-2.5 font-medium">{t("approvals.colProposer")}</th>
                <th className="px-4 py-2.5 font-medium">{t("approvals.colReason")}</th>
                <th className="px-4 py-2.5 font-medium">{t("approvals.colCreated")}</th>
              </tr>
            </thead>
            <tbody>
              {requests.map((req) => (
                <tr
                  key={req.id}
                  onClick={() => setSelectedId(req.id === selectedId ? null : req.id)}
                  className={`border-b border-[var(--border)] last:border-0 cursor-pointer transition-colors hover:bg-[var(--muted)] ${
                    req.id === selectedId ? "bg-[#0d9488]/5" : ""
                  }`}
                >
                  <td className="px-4 py-2.5">
                    <StatusBadge value={statusLabel(req.status)} colorKey={req.status} colorMap={STATUS_COLORS} />
                  </td>
                  <td className="px-4 py-2.5">
                    <span className="font-medium text-[var(--text)]">{req.table_name}</span>
                    <span className="text-[var(--text-muted)]"> / {req.operation}</span>
                  </td>
                  <td className="px-4 py-2.5 text-[var(--text-secondary)]">{req.proposer}</td>
                  <td className="px-4 py-2.5 text-[var(--text-secondary)] max-w-xs truncate">
                    {req.reason ?? "—"}
                  </td>
                  <td className="px-4 py-2.5 text-[var(--text-secondary)] whitespace-nowrap">
                    {formatTime(req.created_at)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      {state.kind === "ok" && requests.length > 0 && !selected && (
        <p className="text-xs text-[var(--text-muted)] mt-3">{t("approvals.selectHint")}</p>
      )}

      {selected && (
        <section className="mt-5 border border-[var(--border)] rounded-xl bg-[var(--surface)] shadow-sm p-5">
          <div className="flex flex-wrap items-center gap-3 mb-4">
            <h2 className="text-lg font-semibold text-[var(--text)]">
              {selected.table_name} / {selected.operation}
            </h2>
            <StatusBadge value={statusLabel(selected.status)} colorKey={selected.status} colorMap={STATUS_COLORS} />
            <span className="text-xs text-[var(--text-muted)] font-mono">{selected.id}</span>
            {selected.status === "pending" && (
              <span className="ml-auto flex gap-2">
                <button
                  disabled={busyId === selected.id}
                  onClick={() => void act(selected, "reject")}
                  className="px-4 py-2 text-sm font-medium rounded-lg border border-red-300 text-red-700 hover:bg-red-50 transition-colors disabled:opacity-50"
                >
                  {t("approvals.reject")}
                </button>
                <button
                  disabled={busyId === selected.id}
                  onClick={() => void act(selected, "approve")}
                  className="px-4 py-2 text-sm font-medium rounded-lg bg-[#0d9488] text-white hover:bg-[#0f766e] transition-colors disabled:opacity-50"
                >
                  {busyId === selected.id ? t("form.saving") : t("approvals.approve")}
                </button>
              </span>
            )}
          </div>

          <dl className="grid gap-x-6 gap-y-2 text-sm sm:grid-cols-2 mb-5">
            <Detail label={t("approvals.colProposer")} value={selected.proposer} />
            <Detail label={t("approvals.colReason")} value={selected.reason ?? "—"} />
            <Detail label={t("approvals.pk")} value={formatValue(selected.pk)} mono />
            <Detail label={t("approvals.colCreated")} value={formatTime(selected.created_at)} />
            <Detail label={t("approvals.colExpires")} value={formatTime(selected.expires_at)} />
            {selected.approver && (
              <Detail label={t("approvals.colApprover")} value={selected.approver} />
            )}
            {selected.decided_at && (
              <Detail label={t("approvals.colDecided")} value={formatTime(selected.decided_at)} />
            )}
            {selected.applied_at && (
              <Detail label={t("approvals.colApplied")} value={formatTime(selected.applied_at)} />
            )}
            {selected.error && (
              <Detail label={t("approvals.colError")} value={selected.error} />
            )}
          </dl>

          <div className="overflow-x-auto border border-[var(--border)] rounded-lg">
            <table className="w-full text-sm">
              <thead>
                <tr className="border-b border-[var(--border)] text-left text-[var(--text-muted)]">
                  <th className="px-4 py-2 font-medium">{t("approvals.colField")}</th>
                  <th className="px-4 py-2 font-medium">{t("approvals.colBefore")}</th>
                  <th className="px-4 py-2 font-medium">{t("approvals.colAfter")}</th>
                </tr>
              </thead>
              <tbody>
                {diffRows(selected).map((row) => (
                  <tr
                    key={row.field}
                    className={`border-b border-[var(--border)] last:border-0 ${
                      row.changed ? "bg-amber-50/60" : ""
                    }`}
                  >
                    <td className="px-4 py-2 font-mono text-xs text-[var(--text-secondary)]">
                      {row.field}
                    </td>
                    <td className="px-4 py-2 break-all text-[var(--text-secondary)]">
                      {formatValue(row.before)}
                    </td>
                    <td
                      className={`px-4 py-2 break-all ${
                        row.changed
                          ? "font-medium text-[var(--text)]"
                          : "text-[var(--text-secondary)]"
                      }`}
                    >
                      {formatValue(row.after)}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </section>
      )}
    </div>
  );
}

function Detail({
  label,
  value,
  mono = false,
}: {
  label: string;
  value: string;
  mono?: boolean;
}) {
  return (
    <div className="flex gap-2">
      <dt className="text-[var(--text-muted)] shrink-0">{label}</dt>
      <dd className={`text-[var(--text)] break-all ${mono ? "font-mono text-xs" : ""}`}>
        {value}
      </dd>
    </div>
  );
}
