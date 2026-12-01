# Common build failures

| In the build log | Likely cause | Fix |
|---|---|---|
| `Authentication failed`, `could not read Username`, 401 or 403 from the Git host | a private repository without a valid token, or an expired one | set `token_secret` or `token` with `set_gitops` |
| `Host key verification failed`, `Permission denied (publickey)` | an SSH repository URL | use the HTTPS URL |
| `couldn't find remote ref` | a wrong `branch` | correct it with `set_gitops` |
| `error resolving dockerfile path`, no such file for the Dockerfile | `dockerfile_path` or `docker_context` doesn't match the repository | correct them, relative to the repository root |
| `COPY failed`, a file missing from the build context | the Dockerfile copies a path outside `docker_context`, or `.dockerignore` excludes it | fix the Dockerfile or the context |
| a `RUN` step returns a non-zero code | the build itself fails: compilation, tests, a package install | reproduce it with `generate_local_build`, and fix it in the repository |
| `MANIFEST_UNKNOWN`, `UNAUTHORIZED` or `denied` pulling the base image | a wrong or private base image | fix the `FROM` line, or make the image reachable |
| `UNAUTHORIZED` or `denied` pushing the image | the registry refuses the push | check `oci_repository`, and ask an admin about the registry's credentials |
| the build's pod is `OOMKilled` or evicted | the build needs more memory than its pod gets | ask an admin; a multi-stage Dockerfile with fewer layers needs less |

A build that succeeds but never reaches the pods: compare the image in
`get_deployment` with the one the build pushed, and look for pull errors in
the Deployment's events (`get_events`).
