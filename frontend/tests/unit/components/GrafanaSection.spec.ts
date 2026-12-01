import { describe, expect, it } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";
import { createVuetify } from "vuetify";
import * as components from "vuetify/components";
import * as directives from "vuetify/directives";
import GrafanaSection from "@/components/settings/GrafanaSection.vue";
import type { ObservabilitySettings } from "@/types/api";
import { emptyObservability } from "@/utils/observability";

const vuetify = createVuetify({ components, directives });

const COLLECTOR = "http://otel-collector.observability:4318";

function mountSection(initial: ObservabilitySettings = emptyObservability()) {
  const wrapper = mount(GrafanaSection, {
    props: {
      modelValue: initial,
      "onUpdate:modelValue": (value: ObservabilitySettings) => wrapper.setProps({ modelValue: value }),
    },
    global: { plugins: [vuetify] },
  });
  return wrapper;
}

describe("GrafanaSection", () => {
  it("shows the bundled dashboard's uid as the default and no link without a URL", () => {
    const wrapper = mountSection();
    const uid = wrapper.find('[data-testid="grafana-mcp-dashboard-uid"] input');
    expect(uid.attributes("placeholder")).toBe("deckwatch-mcp");
    expect(wrapper.find('[data-testid="grafana-link"]').exists()).toBe(false);
  });

  it("edits the Grafana fields, keeps the OTLP endpoints, and shows the link", async () => {
    const wrapper = mountSection({ ...emptyObservability(), otlp_endpoint: COLLECTOR });

    await wrapper.find('[data-testid="grafana-url"] input').setValue("https://grafana.example.com/");
    await flushPromises();
    expect(wrapper.props("modelValue")).toEqual({
      ...emptyObservability(),
      otlp_endpoint: COLLECTOR,
      grafana_url: "https://grafana.example.com/",
    });
    expect(wrapper.find('[data-testid="grafana-link"]').text()).toContain(
      "https://grafana.example.com/d/deckwatch-mcp",
    );

    await wrapper.find('[data-testid="grafana-mcp-dashboard-uid"] input').setValue("team-mcp");
    await flushPromises();
    expect(wrapper.props("modelValue").grafana_mcp_dashboard_uid).toBe("team-mcp");
    expect(wrapper.find('[data-testid="grafana-link"]').text()).toContain("https://grafana.example.com/d/team-mcp");
  });

  it("checks the fields while typing, like the server", async () => {
    const wrapper = mountSection();
    await wrapper.find('[data-testid="grafana-url"] input').setValue("https://admin:secret@grafana.example.com");
    await wrapper.find('[data-testid="grafana-mcp-dashboard-uid"] input').setValue("../admin");
    await flushPromises();
    expect(wrapper.text()).toContain("Must not contain a username or password.");
    expect(wrapper.text()).toContain("Only letters, digits, - and _");
    expect(wrapper.find('[data-testid="grafana-link"]').exists()).toBe(false);
  });
});
