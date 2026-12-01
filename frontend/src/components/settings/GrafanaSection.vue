<script setup lang="ts">
// Settings → Observability → Grafana: where the MCP activity page links to
// deckwatch's MCP dashboard. The parent owns the values (they are part of the
// `observability` block of the settings document it saves). Unlike the OTLP
// endpoints, they apply as soon as they are saved.
import { computed } from "vue";
import type { ObservabilitySettings } from "@/types/api";
import {
  DEFAULT_MCP_DASHBOARD_UID,
  mcpDashboardBase,
  validateDashboardUid,
  validateGrafanaUrl,
} from "@/utils/observability";

type GrafanaField = "grafana_url" | "grafana_mcp_dashboard_uid";

const model = defineModel<ObservabilitySettings>({ required: true });

const urlRules = [(v: string | null) => validateGrafanaUrl(v ?? "") ?? true];
const uidRules = [(v: string | null) => validateDashboardUid(v ?? "") ?? true];

// Clearing a v-text-field yields null; the API expects "" for "not set".
function update(field: GrafanaField, value: string | null) {
  model.value = { ...model.value, [field]: value ?? "" };
}

const link = computed(() => mcpDashboardBase(model.value));
</script>

<template>
  <div data-testid="grafana-section">
    <h3 class="text-h6 mb-2">Grafana</h3>
    <p class="text-body-2 text-secondary mb-3">
      deckwatch's tool call metrics are on its Grafana dashboards, which read
      the metrics deckwatch exports over OTLP. Import the dashboards from the
      repository's <code>dashboards/</code> directory into your Grafana, and
      the MCP activity page links to the MCP dashboard.
    </p>

    <v-row dense>
      <v-col cols="12" md="6">
        <v-text-field
          :model-value="model.grafana_url"
          label="Grafana URL"
          placeholder="https://grafana.example.com"
          persistent-placeholder
          hint="Grafana's base URL, as your browser opens it."
          persistent-hint
          :rules="urlRules"
          clearable
          variant="outlined"
          density="compact"
          data-testid="grafana-url"
          @update:model-value="update('grafana_url', $event)"
        />
      </v-col>
      <v-col cols="12" md="6">
        <v-text-field
          :model-value="model.grafana_mcp_dashboard_uid"
          label="MCP dashboard uid"
          :placeholder="DEFAULT_MCP_DASHBOARD_UID"
          persistent-placeholder
          hint="Leave it empty for the bundled dashboard's uid; set it if you imported the dashboard under another one."
          persistent-hint
          :rules="uidRules"
          clearable
          variant="outlined"
          density="compact"
          data-testid="grafana-mcp-dashboard-uid"
          @update:model-value="update('grafana_mcp_dashboard_uid', $event)"
        />
      </v-col>
    </v-row>

    <p v-if="link" class="text-caption text-medium-emphasis mt-3 mb-0" data-testid="grafana-link">
      The MCP activity page opens <code>{{ link }}</code>, over the time window it shows.
    </p>
  </div>
</template>
