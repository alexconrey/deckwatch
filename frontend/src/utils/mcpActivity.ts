// Helpers for the MCP activity page: its time windows, and reading MCP audit
// rows.

import type { AuditEntry, McpActivityWindow, McpAuditDetail } from "@/types/api";

export const WINDOWS: { value: McpActivityWindow; title: string; seconds: number }[] = [
  { value: "1h", title: "Last hour", seconds: 3600 },
  { value: "24h", title: "Last 24 hours", seconds: 24 * 3600 },
  { value: "7d", title: "Last 7 days", seconds: 7 * 24 * 3600 },
];

export function windowSeconds(window: McpActivityWindow): number {
  return WINDOWS.find((w) => w.value === window)?.seconds ?? 24 * 3600;
}

/** The start of `window` ending at `nowMs`, as RFC 3339 (the audit API's `since`). */
export function windowStart(window: McpActivityWindow, nowMs: number = Date.now()): string {
  return new Date(nowMs - windowSeconds(window) * 1000).toISOString();
}

/**
 * The JSON detail of an MCP audit row, or null when it isn't one: API rows,
 * and MCP rows written before SEC-22, have free-text detail.
 */
export function parseMcpDetail(entry: AuditEntry): McpAuditDetail | null {
  if (entry.source !== "mcp" || !entry.detail.startsWith("{")) return null;
  try {
    const parsed = JSON.parse(entry.detail) as Partial<McpAuditDetail>;
    if (typeof parsed.tool !== "string") return null;
    return {
      argument_keys: [],
      arguments: {},
      duration_ms: 0,
      ...parsed,
    } as McpAuditDetail;
  } catch {
    return null;
  }
}

/**
 * What the client said about itself in `initialize` ("claude-code 2.1.0"),
 * or null when the call wasn't in a session. Self-reported: show it as such,
 * never as who made the call.
 */
export function clientLabel(entry: AuditEntry, detail: McpAuditDetail | null): string | null {
  const name = detail?.client?.name ?? (entry.client_name || undefined);
  const version = detail?.client?.version;
  if (!name && !version) return null;
  return [name ?? "unnamed client", version].filter(Boolean).join(" ");
}

/** The target of an audit row: "deployment prod/web", "namespace staging". */
export function auditTarget(entry: AuditEntry): string {
  const name = [entry.namespace, entry.resource_name].filter(Boolean).join("/");
  return [entry.resource_type, name].filter(Boolean).join(" ");
}

export interface OutcomeMeta {
  label: string;
  icon: string;
  color: string;
}

// Status colors always come with an icon and a label, never color alone.
const OUTCOMES: Record<string, OutcomeMeta> = {
  ok: { label: "ok", icon: "mdi-check-circle", color: "success" },
  error: { label: "error", icon: "mdi-alert-circle", color: "error" },
  denied: { label: "denied", icon: "mdi-cancel", color: "warning" },
  cancelled: { label: "cancelled", icon: "mdi-close-circle-outline", color: "secondary" },
};

export function outcomeMeta(outcome: string): OutcomeMeta {
  return OUTCOMES[outcome] ?? { label: outcome || "unknown", icon: "mdi-help-circle", color: "secondary" };
}

export const ACTIONS = ["write", "delete", "exec", "read"] as const;
export const OUTCOME_VALUES = ["ok", "error", "denied", "cancelled"] as const;
