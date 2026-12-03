# Microsoft Entra Authentication

Deckwatch can require a Microsoft Entra (formerly Azure AD) ID token on its
API. It's off by default
([#359](https://github.com/alexconrey/deckwatch/issues/359)). The
`require_auth` middleware in `src/auth.rs` is layered on the private API
(`/api/*` except the public routes listed under
[What it doesn't cover](#what-it-doesnt-cover)) and on the registry page's
API (`/api/registry/*`); with authentication off it lets every request
through.

The only switch the API obeys is the Helm value `settings.defaults.auth`.
The **Settings → Authentication** switch doesn't protect the API
([#360](https://github.com/alexconrey/deckwatch/issues/360)), and the MCP
endpoint, `/mcp`, never requires a token
([#361](https://github.com/alexconrey/deckwatch/issues/361)). See
[Turning it on](#turning-it-on).

## Entra app registration

1. **Azure Portal → Microsoft Entra ID → App registrations → New registration**
   - Name: `Deckwatch <cluster-name>`
   - Supported account types: *Accounts in this organizational directory only*
   - Redirect URI: **Single-page application (SPA)** →
     `https://deckwatch.example.com/auth/callback`

2. **Authentication** blade
   - Enable *ID tokens* under Implicit / hybrid flows.
   - Add extra redirect URIs for each environment (localhost, staging, prod).

3. **Token configuration** blade
   - Add optional claim `groups` (or `roles` if using app-role-based RBAC)
     for the ID token. Deckwatch reads either.

4. **API permissions** blade
   - Delegated `openid`, `profile`, `email`, `User.Read`.
   - Grant admin consent.

5. Note the **Directory (tenant) ID** and **Application (client) ID** for
   [Turning it on](#turning-it-on).

## Flow diagram

The web UI uses the implicit ID-token flow: Entra returns the ID token to
the browser, which sends it to the API as a bearer token. There is no
server-side code exchange.

```
Browser (web UI)                      Deckwatch API              Entra ID
   |                                        |                        |
   |-- GET /api/settings (public) --------->|                        |
   |<-- auth: enabled, tenant, client ------|  (from the database)   |
   |                                                                 |
   |-- /oauth2/v2.0/authorize?response_type=id_token --------------->|
   |<-- redirect to /auth/callback#id_token=...&state=... -----------|
   |   (checks state and nonce, keeps the token in sessionStorage)   |
   |                                                                 |
   |-- GET /api/namespaces (Authorization: Bearer <token>) -->|      |
   |                                        |-- GET JWKS (cached) -->|
   |                                        |<-- keys ---------------|
   |                                        |-- check signature,     |
   |                                        |   iss, aud, exp        |
   |<-- 200 [namespaces] -------------------|                        |
```

## JWT validation

The `require_auth` middleware in `src/auth.rs` performs these checks:

| Check                | How                                                                 |
|----------------------|---------------------------------------------------------------------|
| Bearer token present | `Authorization: Bearer <jwt>` header                                |
| Signature            | RS256 against Entra JWKS at `/discovery/v2.0/keys`                  |
| Issuer               | `https://login.microsoftonline.com/{tenant_id}/v2.0`                |
| Audience             | Matches the configured `client_id`                                  |
| Expiry               | `exp` claim (enforced by `jsonwebtoken` `Validation`)               |

The JWKS cache lives on `AuthConfig.jwks` (Arc<RwLock<...>>) with a 1h TTL
and on-demand refresh when an unknown `kid` is encountered. Refresh writes
take the write lock with a double-check to avoid stampedes.

## Turning it on

1. Register the app in Entra ID (above).
2. In **Settings → Authentication**, enter the tenant and client IDs (and
   the redirect URI and scopes, if not the defaults), turn the switch on and
   save. The web UI reads these from the database to decide whether to send
   users to Entra to sign in, and does so after a page reload; the API
   doesn't require the token yet. Do this first: once the API requires a
   token, saving settings needs one too. (A fresh install whose Helm values
   set `auth` from the start can skip this step, as its database is seeded
   from the settings ConfigMap.)
3. Set the same values in Helm:

   ```yaml
   settings:
     defaults:
       auth:
         enabled: true
         tenant_id: "<directory (tenant) id>"
         client_id: "<application (client) id>"
   ```

   The chart renders them into the settings ConfigMap (`deckwatch-config` by
   default) on every `helm install` and `helm upgrade`. Editing the
   ConfigMap by hand works too, but the next `helm upgrade` puts the Helm
   values back.
4. Run `helm upgrade`, then restart deckwatch
   (`kubectl rollout restart deployment/<release>`): deckwatch reads `auth`
   only at startup, and a changed ConfigMap doesn't restart the pod. The log
   then says `Entra authentication enforcement is ON`.

Keep the two in step. With the Helm value on and the switch off, the web UI
doesn't sign users in, and its API calls fail with `401`; with the switch on
and the Helm value off, users sign in, but the API still answers requests
without a token. To turn authentication off, go the other way round: the
Helm value first (upgrade and restart), then the switch.

When `enabled` is `false`, or the tenant or client id is blank, the
middleware lets every request through.

## What it doesn't cover

- **`/mcp`.** The MCP endpoint is outside the authentication layer, so MCP
  clients never need a token, with authentication on or off
  ([#361](https://github.com/alexconrey/deckwatch/issues/361)). Restrict who
  can reach deckwatch at the network level.
- **The other public routes:** `/api/healthz`, `/api/readyz`,
  `/api/features`, `GET /api/settings` (the web UI reads `auth` from it
  before sign-in; it masks secrets), `/api/frontend-metrics`, the API docs
  (`/api/docs`, `/api/openapi.yaml`, `/api/docs/pages`), `/api/license`,
  `/api/webhooks/git`, `/api/admission/validate`, `/metrics`, and the OCI
  registry's `/v2/*` (see [REGISTRY.md](REGISTRY.md)).
- **Parts of the web UI.** Log streams, the pod terminal and port-forward,
  among others, open `EventSource` or WebSocket connections or plain
  `fetch` calls that can't send the token yet, so they fail with
  authentication on ([#359](https://github.com/alexconrey/deckwatch/issues/359)).
- **Permissions.** Any valid token can do everything; see
  [RBAC mapping (planned)](#rbac-mapping-planned).

## Extracting the caller in handlers

Once activated, handlers can pull the authenticated user via an axum
`Extension<AuthUser>`:

```rust
use axum::Extension;
use crate::auth::AuthUser;

pub async fn list(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
) -> Result<Json<...>, AppError> {
    tracing::info!(user = ?user.email, "list request");
    // ...
}
```

## RBAC mapping (planned)

Entra groups (or app roles) should map to deckwatch permissions:

| Entra group / role       | Deckwatch capability                            |
|--------------------------|-------------------------------------------------|
| `deckwatch-admins`       | Read/write all namespaces, edit settings        |
| `deckwatch-operators`    | Read/write only allowed namespaces              |
| `deckwatch-viewers`      | Read-only across allowed namespaces             |

The group→capability mapping is not yet implemented — `AuthUser.groups` is
captured and injected into requests, but no handler currently reads it.
Follow-up work: add a policy layer that consults `AuthUser.groups` when
answering `is_namespace_allowed` and settings-write requests.

## Local development

To develop against a real Entra tenant:

1. Add `http://localhost:5173/auth/callback` as an SPA redirect URI.
2. Point vite proxy at your backend and log in via the UI.

To develop without a tenant, leave `auth.enabled` false in both places: the
middleware and the composable both let everything through.
