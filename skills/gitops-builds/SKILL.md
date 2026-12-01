---
name: gitops-builds
description: Set up deckwatch's GitOps builds, which build a Deployment's image from a Git repository with Kaniko and roll it out, then trigger and watch builds, read build logs and fix common build failures. Use when the user wants an app to build and deploy from Git, asks to trigger, watch or rerun a build, or a build failed or never reached the pods.
---

# GitOps builds

For each Deployment with GitOps, deckwatch watches a Git repository (by
polling, or a webhook), builds the image with Kaniko in a Job, pushes it to
the registry and rolls the Deployment out. No external CI is needed.

## Rules

- Repository URLs are HTTPS (`https://host/org/repo`). SSH URLs
  (`git@host:org/repo`) don't work.
- A private repository needs a token: `token_secret` names a shared token
  from deckwatch's settings, and `token` stores one for this Deployment
  only. Ask the user which; never repeat a token in a reply.
- Tell the user before `set_gitops` or `trigger_build`: both change what
  runs.

## Set up

1. The Deployment must exist: `get_deployment`. For a new application, follow
   the deploy-app skill first.
2. `set_gitops` with `namespace`, `deployment_name`, the HTTPS `repo_url`,
   `branch`, and where the Dockerfile is: `dockerfile_path` and
   `docker_context`, relative to the repository root. `oci_repository`
   defaults to deckwatch's own registry when it has one.
3. Builds on every push: `webhook_enabled` with a `webhook_secret`, or polling
   every `poll_interval_seconds`.
4. Check it with `get_gitops` (`namespace`, `name`).

## Build and watch

1. `trigger_build` (`namespace`, `name`) builds the head of the branch.
2. `watch_build` (`namespace`, `deployment_name`) waits for the build, up to
   10 minutes, and returns its status and log. `list_builds` shows the recent
   builds.
3. After a successful build, the Deployment rolls out the new image: watch
   `get_deployment` until every replica is updated and ready.

## Diagnose a failed build

1. `list_builds` (`namespace`, `deployment_name`), then `get_build_log` with
   the failed build's `job_name`. The log outlives the build's Job.
2. Read the first error, not just the last line. Common causes and fixes are
   in [references/build-failures.md](references/build-failures.md).
3. To reproduce the build locally, `generate_local_build` gives an equivalent
   `docker run` of the Kaniko build.
4. Propose the fix (corrected settings, a change in the repository, a token)
   and wait for the user. Then `trigger_build` and `watch_build` again.
