import { beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount, RouterLinkStub } from "@vue/test-utils";
import { createVuetify } from "vuetify";
import * as components from "vuetify/components";
import * as directives from "vuetify/directives";
import type { AuditEntry, AuditPage, ObservabilitySettings } from "@/types/api";

const { mockList, mockSettings } = vi.hoisted(() => ({
  mockList: vi.fn(),
  mockSettings: vi.fn(),
}));

vi.mock("@/api/audit", () => ({ auditApi: { list: mockList } }));
vi.mock("@/api/settings", () => ({ settingsApi: { get: mockSettings } }));

import McpActivityPage from "@/components/pages/McpActivityPage.vue";

const vuetify = createVuetify({ components, directives });

function row(overrides: Partial<AuditEntry>, detail: object = {}): AuditEntry {
  return {
    id: overrides.id ?? "r1",
    timestamp: "2026-11-24T12:00:00Z",
    action: "write",
    resource_type: "deployment",
    resource_name: "web",
    namespace: "prod",
    user_identity: "",
    source: "mcp",
    tool: "apply_manifest",
    outcome: "ok",
    client_name: "",
    detail: JSON.stringify({
      tool: overrides.tool ?? "apply_manifest",
      outcome: overrides.outcome ?? "ok",
      argument_keys: ["manifest"],
      arguments: {},
      duration_ms: 12,
      ...detail,
    }),
    ...overrides,
  };
}

const rows: AuditEntry[] = [
  row(
    { id: "r1", client_name: "claude-code" },
    {
      client: { name: "claude-code", version: "2.1.0", self_reported: true },
      trace_id: "4bf92f3577b34da6a3ce929d0e0e4736",
    },
  ),
  row(
    {
      id: "r2",
      tool: "delete_pod",
      action: "delete",
      outcome: "denied",
      namespace: "kube-system",
      resource_type: "pod",
      resource_name: "etcd-0",
    },
    {
      denied_rule: "namespace_allowlist",
      argument_keys: ["name", "namespace"],
      arguments: { name: "etcd-0", namespace: "kube-system" },
    },
  ),
];

function page(items: AuditEntry[], next_cursor: string | null = null): AuditPage {
  return { items, next_cursor };
}

const GRAFANA = "https://grafana.example.com";

function observability(overrides: Partial<ObservabilitySettings> = {}): ObservabilitySettings {
  return {
    otlp_endpoint: "",
    otlp_metrics_endpoint: "",
    grafana_url: GRAFANA,
    grafana_mcp_dashboard_uid: "",
    ...overrides,
  };
}

function mountPage() {
  return mount(McpActivityPage, { global: { plugins: [vuetify], stubs: { RouterLink: RouterLinkStub } } });
}

describe("McpActivityPage", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockList.mockResolvedValue(page(rows));
    mockSettings.mockResolvedValue({
      tracing: { query_url: "", ui_url: GRAFANA },
      observability: observability(),
    });
  });

  it("lists MCP changes and denials for the window", async () => {
    const w = mountPage();
    await flushPromises();

    expect(mockList).toHaveBeenCalledWith(
      expect.objectContaining({ source: "mcp", limit: 50, since: expect.any(String) }),
    );
    const since = Date.parse(mockList.mock.calls[0][0].since);
    expect(Date.now() - since).toBeGreaterThan(23 * 3600 * 1000);

    const trs = w.findAll("[data-testid='audit-row']");
    expect(trs).toHaveLength(2);
    expect(trs[0].text()).toContain("apply_manifest");
    expect(trs[0].text()).toContain("deployment prod/web");
    expect(trs[1].text()).toContain("denied");
    expect(trs[1].find("[data-testid='denied-rule']").text()).toBe("namespace_allowlist");
    expect(trs[1].text()).toContain("name=etcd-0 namespace=kube-system");
    expect(w.text()).toContain("1 denied");
  });

  it("shows the client as what the client says, never as an identity", async () => {
    const w = mountPage();
    await flushPromises();
    const label = w.findAll("[data-testid='audit-row']")[0].find("[data-testid='client-says']");
    expect(label.text()).toBe("client says claude-code 2.1.0");
    // No session, no client.
    expect(w.findAll("[data-testid='audit-row']")[1].find("[data-testid='client-says']").exists()).toBe(
      false,
    );
  });

  it("links a trace only when the row has one and a tracing UI is set", async () => {
    const w = mountPage();
    await flushPromises();
    const links = w.findAll("[data-testid='view-trace']");
    expect(links).toHaveLength(1);
    const href = links[0].attributes("href") ?? "";
    expect(href.startsWith("https://grafana.example.com/explore?left=")).toBe(true);
    expect(decodeURIComponent(href)).toContain("4bf92f3577b34da6a3ce929d0e0e4736");
    expect(links[0].attributes("rel")).toContain("noopener");
  });

  it("links no trace without a tracing UI", async () => {
    mockSettings.mockResolvedValue({ tracing: null });
    const w = mountPage();
    await flushPromises();
    expect(w.find("[data-testid='view-trace']").exists()).toBe(false);
  });

  it("opens the MCP dashboard in Grafana over the window it shows", async () => {
    const w = mountPage();
    await flushPromises();
    const link = w.find("[data-testid='open-in-grafana']");
    expect(link.attributes("href")).toBe(`${GRAFANA}/d/deckwatch-mcp?from=now-24h&to=now`);
    expect(link.attributes("target")).toBe("_blank");
    expect(link.attributes("rel")).toContain("noopener");
    expect(w.find("[data-testid='grafana-hint']").exists()).toBe(false);

    await w.find("[data-testid='window-toggle']").findAll("button")[2].trigger("click");
    await flushPromises();
    expect(w.find("[data-testid='open-in-grafana']").attributes("href")).toBe(
      `${GRAFANA}/d/deckwatch-mcp?from=now-7d&to=now`,
    );
  });

  it("links to the dashboard uid from settings", async () => {
    mockSettings.mockResolvedValue({ observability: observability({ grafana_mcp_dashboard_uid: "team-mcp" }) });
    const w = mountPage();
    await flushPromises();
    expect(w.find("[data-testid='open-in-grafana']").attributes("href")).toBe(
      `${GRAFANA}/d/team-mcp?from=now-24h&to=now`,
    );
  });

  it("says where to set the Grafana URL, and still lists the audit rows", async () => {
    mockSettings.mockResolvedValue({ tracing: null, observability: observability({ grafana_url: "" }) });
    const w = mountPage();
    await flushPromises();
    expect(w.find("[data-testid='open-in-grafana']").exists()).toBe(false);
    const hint = w.find("[data-testid='grafana-hint']");
    expect(hint.text()).toContain("Settings → Observability");
    expect(hint.findComponent(RouterLinkStub).props("to")).toEqual({
      name: "Settings",
      query: { section: "observability" },
    });
    expect(w.findAll("[data-testid='audit-row']")).toHaveLength(2);
  });

  it("shows no charts and asks Prometheus nothing", async () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch");
    const w = mountPage();
    await flushPromises();
    expect(w.find("canvas").exists()).toBe(false);
    expect(w.text()).not.toContain("Tool calls per minute");
    expect(w.text()).not.toContain("Failed or denied calls");
    expect(fetchSpy).not.toHaveBeenCalled();
    fetchSpy.mockRestore();
  });

  it("filters the rows and follows the window", async () => {
    const w = mountPage();
    await flushPromises();
    mockList.mockClear();

    const outcome = w.findComponent<typeof components.VSelect>("[data-testid='filter-outcome']");
    await outcome.setValue("denied");
    await flushPromises();
    expect(mockList).toHaveBeenLastCalledWith(expect.objectContaining({ outcome: "denied", source: "mcp" }));

    const toggle = w.find("[data-testid='window-toggle']");
    await toggle.findAll("button")[0].trigger("click");
    await flushPromises();
    const since = Date.parse(mockList.mock.calls.at(-1)![0].since);
    expect(Date.now() - since).toBeLessThan(2 * 3600 * 1000);
  });

  it("loads the next page", async () => {
    mockList.mockResolvedValueOnce(page(rows.slice(0, 1), "cursor-1"));
    const w = mountPage();
    await flushPromises();
    mockList.mockResolvedValueOnce(page(rows.slice(1)));
    await w.find("[data-testid='load-more']").trigger("click");
    await flushPromises();
    expect(mockList).toHaveBeenLastCalledWith(expect.objectContaining({ cursor: "cursor-1" }));
    expect(w.findAll("[data-testid='audit-row']")).toHaveLength(2);
    expect(w.find("[data-testid='load-more']").exists()).toBe(false);
  });

  it("says when nothing happened", async () => {
    mockList.mockResolvedValue(page([]));
    const w = mountPage();
    await flushPromises();
    expect(w.find("[data-testid='no-audit-rows']").exists()).toBe(true);
  });
});
