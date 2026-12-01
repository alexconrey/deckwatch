import { describe, expect, it } from "vitest";
import type { AuditEntry } from "@/types/api";
import { auditTarget, clientLabel, outcomeMeta, parseMcpDetail, windowStart } from "@/utils/mcpActivity";

function entry(overrides: Partial<AuditEntry> = {}): AuditEntry {
  return {
    id: "1",
    timestamp: "2026-11-24T12:00:00Z",
    action: "write",
    resource_type: "deployment",
    resource_name: "web",
    namespace: "prod",
    detail: "",
    user_identity: "",
    source: "mcp",
    tool: "apply_manifest",
    outcome: "ok",
    client_name: "",
    ...overrides,
  };
}

describe("parseMcpDetail", () => {
  it("reads an MCP row's JSON detail", () => {
    const d = parseMcpDetail(
      entry({
        detail: JSON.stringify({
          tool: "exec_pod",
          outcome: "denied",
          denied_rule: "namespace_allowlist",
          argument_keys: ["command", "namespace"],
          arguments: { namespace: "kube-system" },
          duration_ms: 1,
        }),
      }),
    );
    expect(d?.denied_rule).toBe("namespace_allowlist");
    expect(d?.argument_keys).toEqual(["command", "namespace"]);
  });

  it("ignores API rows, old free-text MCP rows and bad JSON", () => {
    expect(parseMcpDetail(entry({ source: "api", detail: '{"tool":"x"}' }))).toBeNull();
    expect(parseMcpDetail(entry({ detail: "MCP: created application 'web'" }))).toBeNull();
    expect(parseMcpDetail(entry({ detail: "{not json" }))).toBeNull();
    expect(parseMcpDetail(entry({ detail: '{"outcome":"ok"}' }))).toBeNull();
  });

  it("fills in missing lists", () => {
    const d = parseMcpDetail(entry({ detail: '{"tool":"delete_pod","outcome":"ok"}' }));
    expect(d?.argument_keys).toEqual([]);
    expect(d?.arguments).toEqual({});
  });
});

describe("clientLabel", () => {
  it("prefers the detail's name and version", () => {
    const d = parseMcpDetail(
      entry({
        detail: JSON.stringify({
          tool: "t",
          outcome: "ok",
          client: { name: "claude-code", version: "2.1.0", self_reported: true },
        }),
      }),
    );
    expect(clientLabel(entry({ client_name: "claude-code" }), d)).toBe("claude-code 2.1.0");
  });

  it("falls back to the column, and is null without a client", () => {
    expect(clientLabel(entry({ client_name: "cursor" }), null)).toBe("cursor");
    expect(clientLabel(entry(), null)).toBeNull();
  });
});

describe("row helpers", () => {
  it("names the target", () => {
    expect(auditTarget(entry())).toBe("deployment prod/web");
    expect(auditTarget(entry({ namespace: "", resource_type: "namespace", resource_name: "staging" }))).toBe(
      "namespace staging",
    );
  });

  it("gives every outcome an icon and a label", () => {
    for (const outcome of ["ok", "error", "denied", "cancelled", ""]) {
      const m = outcomeMeta(outcome);
      expect(m.icon).toMatch(/^mdi-/);
      expect(m.label).not.toBe("");
    }
    expect(outcomeMeta("denied").label).toBe("denied");
  });

  it("computes the window start", () => {
    const now = Date.parse("2026-11-24T12:00:00Z");
    expect(windowStart("1h", now)).toBe("2026-11-24T11:00:00.000Z");
    expect(windowStart("7d", now)).toBe("2026-11-17T12:00:00.000Z");
  });
});
