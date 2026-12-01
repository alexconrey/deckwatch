---
name: deploy-app
description: Deploy a new application on deckwatch, with the application, its Deployment from a template, a Service or an Ingress from deckwatch's ingress templates, GitOps builds from an HTTPS repository, and Secrets in its own namespace. Use when the user asks to deploy, onboard or create an app, service, worker or website on deckwatch, or to expose one with an Ingress. To change something already running, use safe-rollout instead.
---

# Deploy an application

Create a deckwatch application and what it needs to run: the application and
its Deployment, its Secrets, a Service or an Ingress, and GitOps builds.

## Rules

- **Don't create anything without telling the user.** First state the
  namespace, the names, the template, the image or repository and the
  hostname, and wait for a go-ahead.
- GitOps repositories are HTTPS URLs (`https://...`), never SSH (`git@...`).
- Secrets are namespace-scoped. Create the application's own Secret in its
  namespace; never reference or copy a Secret from another namespace.
- Don't add IRSA annotations (`eks.amazonaws.com/role-arn`) to service
  accounts yourself. A plugin that provisions cloud resources creates and
  annotates them through `provision_resource`.
- If the server refuses a write (a guardrail, the namespace allowlist), stop
  and report its message. Don't work around it.

## 1. Plan (read-only)

1. The namespace must exist and be allowed: `list_namespaces`. The name must
   be free: `list_applications` and `list_deployments` in the namespace.
2. Pick a template with `list_templates`: `web-app`, `worker`, `cron-job` or
   `static-site`. For an Ingress, `list_ingress_templates` shows the
   configured ingress templates and the default.
3. Agree with the user on the application name (lowercase letters, digits and
   `-`, at most 53 characters), the template, the image or the Git
   repository, the container port, the hostname, and the Secrets the
   application needs.

## 2. Create

1. `create_application` with `namespace`, `name` and `template_id`. It seeds a
   starter Deployment from the template (`create_deployment`, on by default),
   and with `ingress_host` an Ingress from the default ingress template
   (`ingress_template` picks another).
2. Secrets: `create_secret` in the same namespace with the values the user
   gives you (`string_data`). Never invent credentials. Then point the
   Deployment at it: `update_deployment` with `env_from` (a `secret_ref`) or
   `env` (a `secret_key_ref` per variable).
3. The image, if the template's isn't the one: `update_deployment` with
   `image` (and `container` when the pod has more than one).
4. Exposure, if `create_application` didn't create it:
   - Inside the cluster only: `create_service` on the container port.
   - From outside: `create_ingress` with `host`, `service_name`,
     `service_port` and `template` for an ingress template. It creates a
     ClusterIP Service when there's none.
5. Builds from source: follow the gitops-builds skill, or `set_gitops` with
   the HTTPS `repo_url`, `branch` and `dockerfile_path`, then
   `trigger_build`.
6. Cloud resources from plugins (a database, a bucket), if the user asks:
   `list_plugins` for what's loaded, then `provision_resource` for the
   application. A plugin may serve its own skill for this.

## 3. Verify

- `get_application`: the Deployment is a member.
- `get_deployment`: every replica ready. Its pods are Running, with no
  restarts.
- `get_events` for the namespace: no Warning events for the new objects.
- An Ingress: `get_ingress` shows an address, and the Service has endpoints
  (`get_endpoints`).
- If anything fails, follow the troubleshoot-app skill.

Report what you created (the application, Deployment, Secret, Service,
Ingress and GitOps settings) and how to reach the application.
