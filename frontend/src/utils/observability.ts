// Helpers for Settings → Observability: the OTLP endpoints deckwatch exports
// its own telemetry to, and the Grafana the MCP activity page links to.
// Validation mirrors validate_endpoint, validate_grafana_url and
// validate_dashboard_uid in src/telemetry/endpoints.rs so operators get
// feedback while typing; the server validates again on save and is the
// authority.
import type {
  ObservabilitySettings,
  ObservabilityStatus,
  OtlpSignal,
  OtlpSignalExport,
  OtlpSignalStatus,
  OtlpSource,
} from "@/types/api";

export type OtlpField = "otlp_endpoint" | "otlp_metrics_endpoint";

/** The uid of the bundled MCP dashboard (dashboards/deckwatch-mcp.json). */
export const DEFAULT_MCP_DASHBOARD_UID = "deckwatch-mcp";

const MAX_LENGTH = 2048;
const MAX_UID_LENGTH = 40;
const SIGNAL_PATHS = ["/v1/traces", "/v1/metrics", "/v1/logs"];

/** The signals each field carries. */
export const FIELD_SIGNALS: Record<OtlpField, OtlpSignal[]> = {
  otlp_endpoint: ["traces", "logs"],
  otlp_metrics_endpoint: ["metrics"],
};

export const SIGNAL_LABELS: Record<OtlpSignal, string> = {
  traces: "Traces",
  metrics: "Metrics",
  logs: "Logs",
};

export function emptyObservability(): ObservabilitySettings {
  return { otlp_endpoint: "", otlp_metrics_endpoint: "", grafana_url: "", grafana_mcp_dashboard_uid: "" };
}

/**
 * The checks every URL in the block gets: an absolute http:// or https:// URL
 * with a host, without credentials, query string or fragment. Returns the
 * parsed URL, or an error message. `value` is trimmed and not empty.
 */
function checkUrl(value: string, missingScheme: string): URL | string {
  if (value.length > MAX_LENGTH) return `Longer than ${MAX_LENGTH} characters.`;
  // Without a scheme, "collector:4317" would parse as a URL with the scheme
  // "collector".
  if (!value.includes("://")) return missingScheme;
  let url: URL;
  try {
    url = new URL(value);
  } catch {
    return "Not a valid URL.";
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    return `Use http:// or https:// (got ${url.protocol}//).`;
  }
  if (url.username || url.password) {
    return "Must not contain a username or password.";
  }
  if (url.search || url.hash || /[?#]/.test(value)) {
    return "Must not contain a query string or fragment.";
  }
  if (!url.hostname) return "A host is required.";
  return url;
}

/**
 * Validate an OTLP endpoint. Returns an error message, or null when the value
 * is acceptable (empty means "not set").
 */
export function validateOtlpEndpoint(field: OtlpField, raw: string): string | null {
  const value = raw.trim();
  if (value === "") return null;
  const url = checkUrl(value, "Use an http:// or https:// URL: deckwatch exports OTLP over HTTP.");
  if (typeof url === "string") return url;
  const path = url.pathname.replace(/\/+$/, "");
  if (field === "otlp_endpoint") {
    const suffix = SIGNAL_PATHS.find((p) => path.endsWith(p));
    if (suffix) {
      return `Enter the base URL, without ${suffix}: deckwatch appends /v1/traces and /v1/logs.`;
    }
  } else if (path === "") {
    return "Enter the full URL of the receiver, such as http://prometheus.monitoring:9090/api/v1/otlp/v1/metrics.";
  }
  return null;
}

/**
 * Validate the Grafana URL. Returns an error message, or null when the value
 * is acceptable (empty means "no link").
 */
export function validateGrafanaUrl(raw: string): string | null {
  const value = raw.trim();
  if (value === "") return null;
  const url = checkUrl(value, "Use an http:// or https:// URL, such as https://grafana.example.com.");
  return typeof url === "string" ? url : null;
}

/**
 * Validate the MCP dashboard's uid. Returns an error message, or null when
 * the value is acceptable (empty means the bundled dashboard's uid).
 */
export function validateDashboardUid(raw: string): string | null {
  const value = raw.trim();
  if (value.length > MAX_UID_LENGTH) return `At most ${MAX_UID_LENGTH} characters.`;
  if (!/^[A-Za-z0-9_-]*$/.test(value)) return "Only letters, digits, - and _, as in a Grafana dashboard uid.";
  return null;
}

/** The first invalid setting's error, prefixed with its field, or null. */
export function validateObservability(settings: ObservabilitySettings): string | null {
  const checks: [label: string, error: string | null][] = [
    ["OTLP endpoint", validateOtlpEndpoint("otlp_endpoint", settings.otlp_endpoint)],
    ["OTLP metrics endpoint", validateOtlpEndpoint("otlp_metrics_endpoint", settings.otlp_metrics_endpoint)],
    ["Grafana URL", validateGrafanaUrl(settings.grafana_url ?? "")],
    ["MCP dashboard uid", validateDashboardUid(settings.grafana_mcp_dashboard_uid ?? "")],
  ];
  const failed = checks.find(([, error]) => error);
  return failed ? `${failed[0]}: ${failed[1]}` : null;
}

/**
 * The MCP dashboard in the configured Grafana, `<grafana_url>/d/<uid>`, or
 * null without a valid Grafana URL. Checked again here: an href must never be
 * anything but an http(s) URL.
 */
export function mcpDashboardBase(settings: Partial<ObservabilitySettings> | null | undefined): string | null {
  const base = (settings?.grafana_url ?? "").trim().replace(/\/+$/, "");
  const uid = (settings?.grafana_mcp_dashboard_uid ?? "").trim() || DEFAULT_MCP_DASHBOARD_UID;
  if (base === "" || validateGrafanaUrl(base) || validateDashboardUid(uid)) return null;
  return `${base}/d/${uid}`;
}

/**
 * The link to the MCP dashboard for the last `range`, a Grafana relative
 * time such as "24h", or null without a Grafana URL.
 */
export function mcpDashboardUrl(
  settings: Partial<ObservabilitySettings> | null | undefined,
  range: string,
): string | null {
  const base = mcpDashboardBase(settings);
  if (!base) return null;
  return `${base}?${new URLSearchParams({ from: `now-${range}`, to: "now" }).toString()}`;
}

export function sourceLabel(source: OtlpSource): string {
  switch (source) {
    case "env":
      return "Environment";
    case "settings":
      return "Settings";
    default:
      return "Not set";
  }
}

/** Where a signal goes, as one line: the endpoint, or why there's none. */
export function exportSummary(e: OtlpSignalExport): string {
  if (e.source === "unset") return "Not exported";
  if (!e.exported) return `Not exported: ${e.reason ?? "turned off"}`;
  return e.endpoint;
}

/** What the signal is exported to now: as set up at startup. */
export function current(s: OtlpSignalStatus): OtlpSignalExport {
  return s.running ?? s.configured;
}

/** The saved settings send this signal somewhere else from the next start. */
export function changesOnRestart(s: OtlpSignalStatus): boolean {
  return (
    s.running !== null &&
    (s.running.source !== s.configured.source || s.running.endpoint !== s.configured.endpoint)
  );
}

/**
 * When environment variables win over `field` for some of its signals, a
 * sentence saying so, e.g. "Traces use OTEL_EXPORTER_OTLP_TRACES_ENDPOINT
 * instead."; otherwise null.
 */
export function overrideHint(status: ObservabilityStatus | null, field: OtlpField): string | null {
  const fromEnv = (status?.signals ?? []).filter(
    (s) => FIELD_SIGNALS[field].includes(s.signal) && s.configured.source === "env",
  );
  if (fromEnv.length === 0) return null;
  const signals = fromEnv.map((s) => s.signal).join(" and ");
  const vars = [...new Set(fromEnv.map((s) => s.configured.from ?? "an environment variable"))];
  const subject = signals.charAt(0).toUpperCase() + signals.slice(1);
  return `${subject} use ${vars.join(" and ")} instead: an environment variable wins over this setting.`;
}

/** localStorage key remembering the retired endpoint notice was dismissed. */
export const RETIRED_NOTICE_KEY = "deckwatch.retiredOtlpEndpointNotice";

type KeyValueStore = Pick<Storage, "getItem" | "setItem">;

/** The notice for the retired tracing.otlp_endpoint `value` was dismissed in this browser. */
export function retiredNoticeDismissed(value: string, store: KeyValueStore = localStorage): boolean {
  return store.getItem(RETIRED_NOTICE_KEY) === value;
}

/** Remember the notice for `value` was dismissed; a different value shows it again. */
export function dismissRetiredNotice(value: string, store: KeyValueStore = localStorage): void {
  store.setItem(RETIRED_NOTICE_KEY, value);
}
