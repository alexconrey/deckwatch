import { apiFetch } from "./client";
import type {
  AddMemberRequest,
  ApplicationCreateResponse,
  ApplicationDetail,
  ApplicationListResponse,
  ApplicationObservability,
  ApplicationObservabilityUpdate,
  ApplicationPluginEntry,
  CreateApplicationRequest,
  UpdateApplicationRequest,
} from "@/types/api";

export const applicationsApi = {
  list: (ns: string) =>
    apiFetch<ApplicationListResponse>(`/namespaces/${ns}/applications`),

  get: (ns: string, name: string) =>
    apiFetch<ApplicationDetail>(`/namespaces/${ns}/applications/${name}`),

  create: (ns: string, body: CreateApplicationRequest) =>
    apiFetch<ApplicationCreateResponse>(`/namespaces/${ns}/applications`, {
      method: "POST",
      body: JSON.stringify(body),
    }),

  update: (ns: string, name: string, body: UpdateApplicationRequest) =>
    apiFetch<ApplicationDetail>(`/namespaces/${ns}/applications/${name}`, {
      method: "PUT",
      body: JSON.stringify(body),
    }),

  delete: (ns: string, name: string, cascade = false) =>
    apiFetch<void>(
      `/namespaces/${ns}/applications/${name}?cascade=${cascade}`,
      { method: "DELETE" },
    ),

  addMember: (ns: string, name: string, body: AddMemberRequest) =>
    apiFetch<ApplicationDetail>(
      `/namespaces/${ns}/applications/${name}/members`,
      {
        method: "POST",
        body: JSON.stringify(body),
      },
    ),

  removeMember: (ns: string, name: string, kind: string, resource: string) =>
    apiFetch<ApplicationDetail>(
      `/namespaces/${ns}/applications/${name}/members/${kind}/${resource}`,
      { method: "DELETE" },
    ),

  // --- Observability section ---

  /** GET /api/namespaces/{ns}/applications/{name}/observability */
  getObservability: (ns: string, name: string) =>
    apiFetch<ApplicationObservability>(
      `/namespaces/${ns}/applications/${name}/observability`,
    ),

  /** PUT /api/namespaces/{ns}/applications/{name}/observability */
  updateObservability: (
    ns: string,
    name: string,
    body: ApplicationObservabilityUpdate,
  ) =>
    apiFetch<ApplicationObservability>(
      `/namespaces/${ns}/applications/${name}/observability`,
      { method: "PUT", body: JSON.stringify(body) },
    ),

  // --- Plugin association (Feature 2) ---

  /** GET /api/namespaces/{ns}/applications/{name}/plugins */
  listPlugins: (ns: string, name: string) =>
    apiFetch<ApplicationPluginEntry[]>(
      `/namespaces/${ns}/applications/${name}/plugins`,
    ),

  /** POST /api/namespaces/{ns}/applications/{name}/plugins/{plugin} */
  addPlugin: (ns: string, name: string, plugin: string) =>
    apiFetch<void>(
      `/namespaces/${ns}/applications/${name}/plugins/${plugin}`,
      { method: "POST" },
    ),

  /** DELETE /api/namespaces/{ns}/applications/{name}/plugins/{plugin} */
  removePlugin: (ns: string, name: string, plugin: string) =>
    apiFetch<void>(
      `/namespaces/${ns}/applications/${name}/plugins/${plugin}`,
      { method: "DELETE" },
    ),
};
