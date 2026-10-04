# Local deployment profiles

Releases deploys verified artifacts; it never builds a local application during promotion. Docker and native process targets use the same signed checkpoint, preview, human acceptance, and atomic Git main/Run guards. A project selects one target. Existing Cloud Run and OCI checkpoint signatures remain compatible.

## Host Docker

A Docker target can explicitly select `daemon_url: "unix:///var/run/docker.sock"`. This is a trusted development host daemon, with the daemon's full authority; it does not change production ingress or isolation policy. Host-daemon published application ports bind to `127.0.0.1`.

An optional `registry_transport: "127.0.0.1:17450"` maps the signed canonical `registry:5000/project/app@sha256:...` reference to the same repository and digest at the reachable registry authority. Releases pulls that exact transport reference, checks its RepoDigest against the signed digest and its source labels against the checkpoint commit/tree, and deploys the inspected image ID with `--pull never`. The application still receives the canonical signed `IMAGE_DIGEST`, not the transport spelling. Mutable tags and another digest cannot substitute for the accepted artifact.

## Native processes

Configure `native_process` instead of `docker_compose` or `cloud_run`:

```json
{
  "store_root": "/private/system/native-artifacts",
  "runtime_root": "/private/system/native-projects/notes",
  "port": 17422,
  "preview_port": 17432,
  "health_path": "/healthz",
  "runtime_env": {
    "TENANT_TOKENS_JSON": "NOTES_TENANT_TOKENS_JSON"
  }
}
```

The startup gate uses the installed Releases executable by default. A library embedder can explicitly set `launcher` to the absolute path of its qualified Releases executable; this is installation configuration, never checkpoint input. Roots and ports are installation-owned, absolute, and exclusive. The shared archive store contains `<64 lowercase digest hex>.tar`, an uncompressed tar written atomically by the installation publisher. Workers do not receive the Releases controller token. There is no arbitrary artifact URL, executable path, or remote acquisition endpoint.

The signed checkpoint includes `artifact_protocol_version: 1` and:

```json
{
  "kind": "native-archive",
  "digest": "sha256:<64 lowercase hex>",
  "bytes": 12345,
  "platform": {"os": "darwin", "architecture": "arm64"},
  "entrypoint": ["bin/app", "--port", "{port}"],
  "build_id": "qualified-build-id",
  "source": {
    "commit": "<40 lowercase hex>",
    "tree": "<40 lowercase hex>",
    "recipe_digest": "<64 lowercase hex>"
  }
}
```

Supported platforms are `linux` and `darwin`, with `arm64` or `x86_64`. The existing checkpoint `artifact_digest` and `build_id` equal the typed descriptor's values. Its source commit/tree must equal the checkpoint identities. Native payloads use the distinct HMAC domain `horde-native-checkpoint-v1` followed by one NUL byte. The legacy OCI domain is unchanged; native metadata cannot be authenticated with an OCI signature. Authenticated `GET /v1/capabilities` advertises the version, domain, and tar format before a caller submits native work.

Releases snapshots and verifies the bounded archive bytes before parsing. The archive may contain only regular files and directories with ordinary relative names, such as `bin/app`; absolute paths, parent traversal, dot entries, duplicate names, links, and special files are rejected. Both raw and expanded bytes are limited to 256 MiB, with at most 10,000 entries. The entrypoint must be an executable ELF or thin Mach-O binary matching the signed host platform. Shell and script entrypoints are rejected. Files are extracted into the digest-addressed private runtime, and every file is compared against the signed archive before a later deployment reuses it.

The executable runs directly with signed argv. Arguments and configured environment values can substitute `{port}` and `{state_dir}`. Releases clears inherited environment, supplies a minimal system PATH, and sets `PORT`, `LISTEN_ADDR`, `DATABASE_PATH`, and `SYSTEM_RELEASE_*` source/build/artifact identities. Configured application environment uses the existing allowlist and cannot override release identities or change the loopback listener. A custom `DATABASE_PATH` or `SQLITE_PATH` must remain in the selected slot's state directory, for example `{state_dir}/notes.sqlite`.

Preview and accepted deployments have separate ports, locks, process records, private logs, and application state under `runtime_root/preview` and `runtime_root/accepted`. Process reuse requires the exact artifact, argv/environment fingerprint, owner account, OS process-start identity, executable path/hash, and healthy loopback listener owned by that PID. Linux identities include boot/start ticks; macOS uses microsecond OS process-start information. A recycled or unrelated PID is never killed. A one-shot internal exec gate waits on an inherited pipe until the controller has persisted and synced the exact PID ownership receipt. Controller death or a bounded gate timeout before that commit exits the helper without launching the application; after permission, the helper directly execs the binary in the same PID. It is not a supervisor daemon. Failed startup kills and reaps only the newly spawned child. Process inspection requires `lsof` on the deployment host. Operator installation rollback retains the prior signed checkpoint/artifact and compatible state; this target does not manufacture an equivalent identity.

## Qualification

`cargo test --locked` includes a real native binary build, verified tar, signed preview, atomic smart-HTTP Git promotion, accepted target, restart/replay, and tampered archive rejection. Existing stale-head, moved-Run, acceptance, uncertain-push, and guarded recovery regressions remain in the suite. `cargo fmt --all --check` and `cargo clippy --locked --all-targets -- -D warnings` are required before publication. These repository checks do not replace installation qualification of the published native and Docker artifacts.
