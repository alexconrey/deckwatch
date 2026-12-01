<script setup lang="ts">
// MCP activity: what MCP clients changed or were refused (SEC-22 audit rows,
// from deckwatch's database), and a link to the MCP dashboard in Grafana for
// tool call rates, errors and latency.
import { computed, reactive, ref, watch } from "vue";
import { auditApi } from "@/api/audit";
import { settingsApi } from "@/api/settings";
import { traceUrlFor } from "@/api/tracing";
import { usePolling } from "@/composables/usePolling";
import type { AuditEntry, McpActivityWindow, ObservabilitySettings, TracingSettings } from "@/types/api";
import { formatTimestamp } from "@/utils/format";
import {
  ACTIONS,
  OUTCOME_VALUES,
  WINDOWS,
  auditTarget,
  clientLabel,
  outcomeMeta,
  parseMcpDetail,
  windowStart,
} from "@/utils/mcpActivity";
import { mcpDashboardUrl } from "@/utils/observability";

const timeWindow = ref<McpActivityWindow>("24h");

// --- Audit rows (changes and denials) ----------------------------------------

const filters = reactive<{ action: string | null; outcome: string | null; client: string | null }>({
  action: null,
  outcome: null,
  client: null,
});
const rows = ref<AuditEntry[]>([]);
const nextCursor = ref<string | null>(null);
const rowsLoading = ref(false);
const rowsError = ref<string | null>(null);
// Every client name seen in the window, for the filter.
const seenClients = ref<string[]>([]);

function auditQuery(cursor?: string) {
  return {
    source: "mcp" as const,
    since: windowStart(timeWindow.value),
    action: filters.action ?? undefined,
    outcome: filters.outcome ?? undefined,
    client: filters.client ?? undefined,
    limit: 50,
    cursor,
  };
}

async function loadRows(more = false) {
  rowsLoading.value = true;
  try {
    const page = await auditApi.list(auditQuery(more ? (nextCursor.value ?? undefined) : undefined));
    rows.value = more ? [...rows.value, ...page.items] : page.items;
    nextCursor.value = page.next_cursor;
    const clients = new Set(seenClients.value);
    for (const r of page.items) if (r.client_name) clients.add(r.client_name);
    seenClients.value = [...clients].sort();
    rowsError.value = null;
  } catch (e) {
    rowsError.value = e instanceof Error ? e.message : "Failed to load the audit log";
  } finally {
    rowsLoading.value = false;
  }
}

const actionItems: string[] = [...ACTIONS];
const outcomeItems: string[] = [...OUTCOME_VALUES];

const deniedCount = computed(() => rows.value.filter((r) => r.outcome === "denied").length);

interface Row {
  entry: AuditEntry;
  client: string | null;
  keys: string[];
  values: string;
  deniedRule: string | null;
  traceUrl: string | null;
}

const tracing = ref<TracingSettings | null>(null);
const observability = ref<ObservabilitySettings | null>(null);
const settingsLoaded = ref(false);

const tableRows = computed<Row[]>(() =>
  rows.value.map((entry) => {
    const detail = parseMcpDetail(entry);
    const traceId = detail?.trace_id;
    const ui = tracing.value?.ui_url ?? "";
    return {
      entry,
      client: clientLabel(entry, detail),
      keys: detail?.argument_keys ?? [],
      values: Object.entries(detail?.arguments ?? {})
        .map(([k, v]) => `${k}=${v}`)
        .join(" "),
      deniedRule: detail?.denied_rule ?? null,
      // Only when deckwatch exports traces (the row has a trace id) and a
      // tracing UI is configured in Settings.
      traceUrl: traceId && ui ? traceUrlFor(tracing.value?.backend_kind ?? "tempo", ui, traceId) : null,
    };
  }),
);

// The trace viewer for the rows' trace links, and Grafana for the MCP
// dashboard link.
async function loadSettings() {
  try {
    const settings = await settingsApi.get();
    tracing.value = settings.tracing ?? null;
    observability.value = settings.observability ?? null;
  } catch {
    tracing.value = null;
    observability.value = null;
  } finally {
    settingsLoaded.value = true;
  }
}

// The MCP dashboard in Grafana, over the same window as the rows.
const grafanaUrl = computed(() => mcpDashboardUrl(observability.value, timeWindow.value));
const settingsLink = { name: "Settings", query: { section: "observability" } };

// --- Refresh -----------------------------------------------------------------

let settingsRequested = false;
async function refresh() {
  if (!settingsRequested) {
    settingsRequested = true;
    void loadSettings();
  }
  await loadRows();
}

const { refresh: refreshNow } = usePolling(refresh, 30000);

watch(timeWindow, () => {
  seenClients.value = [];
  refreshNow();
});
watch(filters, () => void loadRows());
</script>

<template>
  <div>
    <div class="d-flex align-center flex-wrap ga-3 mb-1">
      <h2 class="text-h5">MCP activity</h2>
      <v-spacer />
      <v-btn
        v-if="grafanaUrl"
        :href="grafanaUrl"
        target="_blank"
        rel="noopener noreferrer"
        variant="tonal"
        size="small"
        prepend-icon="mdi-chart-line"
        append-icon="mdi-open-in-new"
        data-testid="open-in-grafana"
      >
        Open in Grafana
      </v-btn>
      <v-btn-toggle
        v-model="timeWindow"
        mandatory
        density="compact"
        variant="outlined"
        divided
        aria-label="Time window"
        data-testid="window-toggle"
      >
        <v-btn v-for="w in WINDOWS" :key="w.value" :value="w.value" size="small">
          {{ w.title }}
        </v-btn>
      </v-btn-toggle>
    </div>
    <p class="text-body-2 text-medium-emphasis mb-4">
      Every change MCP clients made and every call a guardrail refused, from the audit log. Tool
      call rates, errors and latency are on deckwatch's MCP dashboard in Grafana.
    </p>

    <v-alert
      v-if="settingsLoaded && !grafanaUrl"
      type="info"
      variant="tonal"
      density="compact"
      class="mb-4"
      data-testid="grafana-hint"
    >
      To open the MCP dashboard from here, set the Grafana URL in
      <router-link :to="settingsLink">Settings → Observability</router-link>.
    </v-alert>

    <!-- Audit rows -->
    <v-card variant="outlined">
      <v-card-title class="d-flex align-center flex-wrap ga-2 text-subtitle-1">
        <span>Changes and denials</span>
        <v-chip v-if="deniedCount" color="warning" size="small" variant="tonal" prepend-icon="mdi-cancel">
          {{ deniedCount }} denied
        </v-chip>
      </v-card-title>
      <v-card-subtitle class="pb-2">
        Every MCP tool call that wrote, deleted or ran a command, and every call a guardrail refused.
        Reads that went through aren't recorded.
      </v-card-subtitle>
      <v-card-text>
        <div class="d-flex flex-wrap ga-3 mb-3">
          <v-select
            v-model="filters.action"
            :items="actionItems"
            label="Action"
            density="compact"
            variant="outlined"
            hide-details
            clearable
            style="max-width: 180px"
            data-testid="filter-action"
          />
          <v-select
            v-model="filters.outcome"
            :items="outcomeItems"
            label="Outcome"
            density="compact"
            variant="outlined"
            hide-details
            clearable
            style="max-width: 180px"
            data-testid="filter-outcome"
          />
          <v-select
            v-model="filters.client"
            :items="seenClients"
            label="Client (self-reported)"
            density="compact"
            variant="outlined"
            hide-details
            clearable
            style="max-width: 240px"
            data-testid="filter-client"
          />
        </div>

        <v-alert v-if="rowsError" type="error" variant="tonal" class="mb-3">{{ rowsError }}</v-alert>

        <div
          v-if="!rowsLoading && !rowsError && rows.length === 0"
          class="text-center py-6 text-medium-emphasis text-body-2"
          data-testid="no-audit-rows"
        >
          No MCP changes or denials in this window.
        </div>

        <v-table v-else density="compact" :style="{ opacity: rowsLoading ? 0.6 : 1 }">
          <thead>
            <tr>
              <th>Time</th>
              <th>Tool</th>
              <th>Outcome</th>
              <th>Target</th>
              <th>Arguments</th>
              <th>Client</th>
              <th />
            </tr>
          </thead>
          <tbody>
            <tr v-for="r in tableRows" :key="r.entry.id" data-testid="audit-row">
              <td class="text-no-wrap">{{ formatTimestamp(r.entry.timestamp) }}</td>
              <td>
                <div class="font-weight-medium">{{ r.entry.tool }}</div>
                <div class="text-caption text-medium-emphasis">{{ r.entry.action }}</div>
              </td>
              <td>
                <v-chip
                  :color="outcomeMeta(r.entry.outcome).color"
                  :prepend-icon="outcomeMeta(r.entry.outcome).icon"
                  size="small"
                  variant="tonal"
                  label
                >
                  {{ outcomeMeta(r.entry.outcome).label }}
                </v-chip>
                <div v-if="r.deniedRule" class="text-caption text-medium-emphasis" data-testid="denied-rule">
                  {{ r.deniedRule }}
                </div>
              </td>
              <td>{{ auditTarget(r.entry) }}</td>
              <td>
                <div v-if="r.values" class="text-caption">{{ r.values }}</div>
                <div v-if="r.keys.length" class="text-caption text-medium-emphasis">
                  keys: {{ r.keys.join(", ") }}
                </div>
              </td>
              <td>
                <v-tooltip
                  v-if="r.client"
                  location="top"
                  text="What the client said about itself when it connected. Not verified: a label, not the caller's identity."
                >
                  <template #activator="{ props: tip }">
                    <span v-bind="tip" class="text-body-2" data-testid="client-says">
                      <span class="text-medium-emphasis">client says</span> {{ r.client }}
                    </span>
                  </template>
                </v-tooltip>
                <span v-else class="text-medium-emphasis">–</span>
              </td>
              <td class="text-right">
                <v-btn
                  v-if="r.traceUrl"
                  :href="r.traceUrl"
                  target="_blank"
                  rel="noopener noreferrer"
                  size="small"
                  variant="text"
                  append-icon="mdi-open-in-new"
                  data-testid="view-trace"
                >
                  View trace
                </v-btn>
              </td>
            </tr>
          </tbody>
        </v-table>

        <div v-if="nextCursor" class="text-center mt-3">
          <v-btn variant="text" :loading="rowsLoading" data-testid="load-more" @click="loadRows(true)">
            Load more
          </v-btn>
        </div>
      </v-card-text>
    </v-card>
  </div>
</template>

