# Embedded OCI Registry

Deckwatch ships with an optional [OCI Distribution Spec v1.1] registry
built into the same axum binary. When turned on, deckwatch:

- Serves `/v2/*` on its main container port, so it acts as a real OCI
  registry that `docker push`, `podman push`, and `kaniko` all speak to
  natively.
- Publishes a browsable UI at `/registry` that lists repositories, tags,
  manifests, and layer sizes.
- Auto-populates a **Deckwatch Registry (local)** entry in the GitOps
  dialog's OCI Registries dropdown so operators don't have to type the
  in-cluster URL by hand.
- Has kaniko push over plain HTTP when the destination is in-cluster or
  local, and over HTTPS through an ingress otherwise (see
  [Plain HTTP or HTTPS](#plain-http-or-https)).

The goal is to eliminate the need for an external registry (ECR, Docker
Hub, GHCR) for local / dev / airgap deployments.

## Storage backends

The registry supports two storage backends: **filesystem** (default) and
**S3**. Both are fully implemented and production-ready.

### Filesystem storage

Layers and manifests are stored on a PVC mounted at `/data/registry`.
This is the simplest option for single-node or dev clusters.

### S3 storage

Layers and manifests are stored in an S3-compatible bucket. This is
preferred for production because it decouples storage from the pod
lifecycle and scales without resizing PVCs. It doesn't make more than one
deckwatch replica safe: run one replica; multi-replica isn't supported yet
([#397](https://github.com/alexconrey/deckwatch/issues/397)).

## Enabling the registry

The registry is controlled exclusively by the `registry.enabled` Helm
value -- there is no runtime toggle in the settings page. Set
`registry.enabled: true` in your Helm values and `helm upgrade`:

### Filesystem Helm values

```yaml
registry:
  enabled: true
  storage: filesystem        # default

  # Filesystem-specific options
  storageSize: 10Gi
  storageClassName: ""       # empty = cluster default
  accessMode: ReadWriteOnce  # run one deckwatch replica with any mode (#397)

  service:
    port: 5000               # kaniko's default port

  # Optional — leave empty to derive `<fullname>-registry.<ns>.svc.cluster.local:5000`
  publicUrl: ""
  # Optional — in-cluster address kaniko pushes to over plain HTTP
  internalUrl: ""

  # Only enable behind TLS + an auth proxy. No auth in the registry itself.
  ingress:
    enabled: false
```

### S3 Helm values

```yaml
registry:
  enabled: true
  storage: s3

  s3:
    bucket: my-deckwatch-registry
    region: us-east-1
    # Optional — defaults to the AWS SDK default endpoint.
    # Set this for MinIO or other S3-compatible stores.
    endpoint: ""
    # Optional — prefix all keys under this path.
    prefix: ""

  service:
    port: 5000
  publicUrl: ""
  internalUrl: ""
  ingress:
    enabled: false
```

Credentials are resolved via the standard AWS credential chain (IRSA,
instance profile, env vars, `~/.aws/credentials`). For MinIO, set the
`endpoint` and pass `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` via
environment variables or a Kubernetes Secret.

### MinIO for local development

MinIO is a lightweight S3-compatible object store that runs in a single
container. It is the recommended way to test the S3 backend locally:

```bash
# Start MinIO
docker run -d --name minio \
  -p 9000:9000 -p 9001:9001 \
  -e MINIO_ROOT_USER=minioadmin \
  -e MINIO_ROOT_PASSWORD=minioadmin \
  minio/minio server /data --console-address ":9001"

# Create the bucket
mc alias set local http://localhost:9000 minioadmin minioadmin
mc mb local/deckwatch-registry
```

Then configure the registry to point at MinIO:

```yaml
registry:
  enabled: true
  storage: s3
  s3:
    bucket: deckwatch-registry
    region: us-east-1
    endpoint: http://minio.default.svc.cluster.local:9000
```

This provisions:

- When using **filesystem** storage: a `PersistentVolumeClaim`
  (`<release>-registry`) mounted at `/data/registry` on the deckwatch pod.
- A separate `Service` (`<release>-registry`) on port 5000 pointing at
  the same pod, so kaniko can push to a stable `registry:5000` URL.
- Environment variables (`DECKWATCH_REGISTRY_ENABLED`,
  `DECKWATCH_REGISTRY_ROOT` or `DECKWATCH_REGISTRY_S3_BUCKET`,
  `DECKWATCH_REGISTRY_PUBLIC_URL`) that turn on the `/v2/*` endpoints
  inside the app.

## Pushing with kaniko (via deckwatch GitOps)

Once the registry is enabled, the GitOps dialog on any deployment shows
**Deckwatch Registry (local)** as the first entry in the OCI Registries
dropdown. Pick it, save, and the very next build:

1. Kaniko is launched with:
   ```
   --destination=<release>-registry.<ns>.svc.cluster.local:5000/<app>:<sha>
   --insecure-registry=<release>-registry.<ns>.svc.cluster.local:5000
   ```
2. Kaniko streams layers to the registry over HTTP.
3. The manifest lands in the registry, `read_meta` writes a sidecar with
   the media type + digest, and the tag becomes visible in the Registry
   UI within seconds.
4. Deckwatch patches the target Deployment's container image to the new
   ref, and Kubernetes pulls it from the same registry.

## Plain HTTP or HTTPS

The registry itself serves plain HTTP. Whether a build reaches it over
plain HTTP or HTTPS depends on the address it pushes to:

| Setup | `publicUrl` | `internalUrl` | Kaniko pushes to | Over |
|---|---|---|---|---|
| Chart default | empty (the Service) | empty | the Service | plain HTTP |
| Ingress with TLS | `registry.example.com` | empty | the ingress | HTTPS |
| Ingress, push in-cluster | `registry.example.com` | the Service | the Service | plain HTTP |
| k3d (pulls via NodePort) | `localhost:30500` | the Service | the Service | plain HTTP |

deckwatch uses plain HTTP for `internalUrl`, and for a `publicUrl` that is
in-cluster or local: a Service name (a single label, or ending in `.svc` or
`.cluster.local`), `localhost`, or an IP. It takes any other `publicUrl` to
be an ingress with TLS, and builds push to it over HTTPS. Plain HTTP means
kaniko's `--insecure-registry`, crane's `--insecure` for the multi-arch
manifest, and an `http://` URL for the check that a pushed image can be
pulled before the Deployment is updated.

If your `publicUrl` is a hostname that serves the registry without TLS, set
`internalUrl`, to the Service or to that same hostname. Builds then push to
it over plain HTTP.

Don't mark an HTTPS registry insecure, for example with
`--insecure-registry` in `extra_kaniko_args`. Kaniko then also tries
`http://` whenever `https://` takes more than 300 ms to answer. If the
ingress redirects HTTP to HTTPS and `http://` answers first, the layer
upload is re-sent as a `GET` and the push fails with
`NAME_UNKNOWN: unknown route`
([#419](https://github.com/alexconrey/deckwatch/issues/419)).

## Pushing manually with docker or podman

Port-forward the registry Service:

```bash
kubectl -n deckwatch port-forward svc/<release>-registry 5000:5000
```

Then push against `localhost:5000`. `docker` insists on TLS by default,
so add `localhost:5000` to `daemon.json`'s `insecure-registries` list.
Podman is happier with `--tls-verify=false`:

```bash
podman push --tls-verify=false my-image:latest localhost:5000/my-image:latest
```

## Browsing images

Visit `/registry` in the deckwatch UI. The page shows:

- **Left pane**: every repository with tag count and total (compressed)
  size, plus a filter box.
- **Right pane**: tag table for the selected repo with digest, size,
  and push time.
- **Manifest button**: opens a dialog showing the raw manifest, the
  config blob, and every layer's digest/size/media type.
- **Delete button**: removes a tag from the registry. Blobs are kept
  (they may be shared with other tags); there's no garbage collector.

## Storage layout

### Filesystem layout

When using **filesystem** storage, everything lives under
`DECKWATCH_REGISTRY_ROOT` (default `/data/registry`):

```
blobs/sha256/<hex>          content-addressable layer + config blobs
uploads/<uuid>              in-flight blob uploads (auto-cleared on finalize)
manifests/<repo>/<ref>      manifest bytes, indexed by tag AND by digest
manifests/<repo>/_meta/     sidecar JSON with media_type + digest + size
```

The store is safe under concurrent writes because every finished upload
is `rename(2)`'d into the CAS blob path — POSIX atomicity gives us
tearing-free reads even mid-push.

### S3 key layout

When using **S3** storage, the same logical structure is mapped to object
keys under the configured `prefix`:

```
<prefix>/blobs/sha256/<hex>
<prefix>/uploads/<uuid>
<prefix>/manifests/<repo>/<ref>
<prefix>/manifests/<repo>/_meta/<ref>.json
```

S3's read-after-write consistency ensures newly pushed layers are
immediately visible.

## Sizing the PVC

Kaniko emits one compressed layer per Dockerfile `RUN` plus one config
blob per image. Rough guidance:

| Use case              | PVC size |
|-----------------------|----------|
| Single dev deployment | 5Gi      |
| ~20 service images    | 10Gi     |
| CI mirror / airgap    | 50Gi+    |

Bump `registry.storageSize` and re-apply; expanding a PVC works on any
StorageClass with `allowVolumeExpansion: true`. Downsizing is not
supported by Kubernetes — you must delete + recreate.

## Migrating to an external registry

The embedded registry is intentionally low-ceiling: no auth, no
replication, no garbage collection, no signing. When you outgrow it:

1. In Settings → OCI Registries, add your external registry (ECR, GHCR,
   Harbor, etc.).
2. On each GitOps-enabled deployment, switch the OCI Registry dropdown
   to the new entry.
3. Trigger a build. Kaniko will now push to the external registry and
   the deployment will pull from there on the next reconcile.
4. Once the new registry is serving production, set
   `registry.enabled: false` and `helm upgrade`. The PVC is retained by
   default (per Kubernetes conventions) — delete it manually if you're
   sure you don't want the old images anymore.

You can run both registries simultaneously while you migrate: the
"Deckwatch Registry (local)" entry just moves down in the dropdown once
you add another.

## Security posture

The registry has **no authentication** on the `/v2/*` endpoints. This is
deliberate — auth is a deployment concern, not a registry concern.
Options in order of preference:

1. **Keep it on ClusterIP only** (default). Kaniko and kubelets in the
   cluster reach it; nothing outside does. This is fine for most
   dev/local setups.
2. **Add an auth proxy in front of the Ingress** if you enable
   `registry.ingress`. Use OAuth2-proxy, mTLS at the ingress
   controller, or a bearer-token sidecar.
3. **Use NetworkPolicies** to restrict which pods can hit the registry
   Service — usually just kaniko builder jobs and the deckwatch pod
   itself.

Do **not** enable the registry Ingress without one of (2) or (3) — an
unauthenticated public OCI registry is a very effective mining
platform for other people.

[OCI Distribution Spec v1.1]: https://github.com/opencontainers/distribution-spec/blob/main/spec.md
