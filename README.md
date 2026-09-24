# Releases

Releases promotes a reviewed Run checkpoint without creating a pull request or waiting for a GitHub push workflow. It accepts a Horde-signed validation checkpoint and an Adam-signed acceptance, checks the matching preview built by this service, moves `main` only when the expected old commit still owns it, and deploys that exact OCI digest to Cloud Run.

```mermaid
flowchart LR
  H[Horde validated checkpoint] --> P[Releases preview build]
  P --> V[Stable Run preview URL]
  V --> A[Accepted preview ID and digest]
  A --> G[Compare and advance main]
  G --> D[Cloud Run production deploy]
  D --> R[Verified release record]
```

The service uses the standard Git protocol for its configured remote. A WALGIT URL and an external Git URL use the same adapter. The repository can run independently with one SQLite database and a project configuration file. The system installation runs one Releases replica with a persistent volume; separate installations do not share databases.

## Run locally

Install Rust 1.98 or newer, Git, and the Google Cloud CLI. Copy `config.example.json` to a private path and edit its project mapping. Set `RELEASES_CONFIG`, `RELEASES_DB`, `RELEASES_API_TOKEN` (at least 32 bytes), `RELEASES_HORDE_ATTESTATION_KEY` (base64 of the shared 32-byte Horde checkpoint key), and `RELEASES_ADAM_ACCEPTANCE_KEY` (base64 of the separate 32-byte Adam acceptance key). Use `cargo run -- serve`; the default listener is `127.0.0.1:8082`, and `/healthz` returns 200. Set `RELEASES_BIND=0.0.0.0:8082` only behind an authenticated service boundary.

The Cloud Run project, region, service, image repository prefix, build identity, deploy identity, and Git remote come from operator-owned configuration. Clients cannot select arbitrary targets. `gcloud` uses service account impersonation; the runtime identity needs permission to impersonate the configured identities. The target application's health endpoint must use HTTPS.

## API

`POST /v1/previews` accepts `{checkpoint_payload_b64, checkpoint_signature_hex}`. The checkpoint payload is the exact JSON bytes emitted by Horde, base64 encoded. The signature is lowercase hex HMAC-SHA256 over `horde-run-checkpoint-v1\0` plus those bytes using the dedicated shared key. The decoded payload contains tenant, project, Thread, Brief, Run, branch ref, commit SHA, validation ID, and passed check command arrays. A preview is keyed to one Run commit and validation; the Cloud Run service URL remains stable for the Run while later checkpoints can replace its image. `GET /v1/previews/{preview_id}` returns its state, commit, image digest, build ID, and URL.

`POST /v1/releases` accepts:

```json
{
  "idempotency_key": "release-request-123",
  "expected_main_head": "0123456789abcdef0123456789abcdef01234567",
  "checkpoint_payload_b64": "<Horde checkpoint JSON bytes in base64>",
  "checkpoint_signature_hex": "<hex HMAC-SHA256>",
  "preview_id": "<ready preview ID>",
  "artifact_digest": "us-central1-docker.pkg.dev/project/apps/app@sha256:<64 hex digits>",
  "acceptance_payload_b64": "<Adam acceptance JSON bytes in base64>",
  "acceptance_signature_hex": "<hex HMAC-SHA256>"
}
```

The Adam acceptance is a separate signed JSON payload with the same tenant, project, Thread, Brief, Run, branch, commit, validation ID, preview ID, and digest. It also carries `decision: "accept"`, actor ID, and RFC3339 acceptance time. Its signature covers `adam-run-acceptance-v1\0` plus the exact decoded bytes. Releases rejects absent, invalid, rejected, or mismatched acceptance before any Git write. Signals must obtain acceptance through Adam's policy rather than hold the Releases promotion credential.

The response and `GET /v1/releases/{idempotency_key}?tenant_id=<tenant>&project_id=<project>` return schema version 1, tenant/project/Thread/Brief/Run/branch/validation/preview IDs, accepting actor ID, state, accepted commit and digest, update time, and any hold or retry reason. Idempotency and status lookup are scoped by tenant and project; the same caller key may be used in another project without collision. Mutating and status routes require `Authorization: Bearer <RELEASES_API_TOKEN>`. Keep this token only in the trusted Adam backend; public clients and Signals do not receive it. Use the same idempotency key when retrying an uncertain response; a changed request under that key is rejected. `held` means the Run or `main` changed, the update cannot fast-forward, or policy blocked promotion. `retryable_failure` means an external operation failed and the same request may be retried. A release is `succeeded` only after Cloud Run reports the exact ready revision and image, all traffic targets that revision, and the service's HTTPS health URL succeeds.

The Git update uses an old-SHA lease after verifying ancestry. That makes the expected-head comparison atomic while guaranteeing that the update is a fast-forward. A source host that requires PR-only updates will reject the write; Releases does not bypass its policy. A completed Git update followed by deployment failure is retained as a retryable partial release. A Run branch moving after that Git update does not erase the accepted checkpoint or stop its deployment; a subsequent `main` move still requires operator reconciliation.

## Release events

Each release state change is written to the same SQLite transaction as its release record. `GET /v1/events?tenant_id=<tenant>&project_id=<project>&cursor=0&limit=50` returns `{events, next_cursor}` for that tenant and project in insertion order, with a maximum page size of 100. Pass `next_cursor` with the same scope on the next request; replaying a cursor returns the same event IDs. Events from other projects never enter the page or its cursor calculation. Each event uses the system v1 envelope, `event_type: "release.state_changed"`, and includes tenant, project, Thread, Brief, Run, branch, commit, artifact digest, release ID, idempotency key, state, and reason. The endpoint requires the private Releases bearer token and is intended for Adam's backend, not public clients.

## Publish the Releases image explicitly

The Releases service has no GitHub-triggered publish or deploy workflow. An operator invokes the native CLI after the selected commit reaches `origin/main`. Configure a GAR Docker repository with **immutable tags** and the required Cloud Build and Artifact Registry permissions, then run:

```sh
cargo run --locked --bin release-image -- \
  --commit-sha "$(git rev-parse HEAD)" \
  --version v0.1.0 \
  --image us-central1-docker.pkg.dev/PROJECT/apps/releases \
  --project PROJECT \
  --location us-central1 \
  --repository apps \
  --build-bucket PROJECT-system-releases-builds \
  --builder-service-account projects/PROJECT/serviceAccounts/builder@PROJECT.iam.gserviceaccount.com \
  --submitter-service-account submitter@PROJECT.iam.gserviceaccount.com
```

The CLI requires a clean checkout whose HEAD and remote `main` both match `--commit-sha`. Create the specified GCS bucket beforehand and grant the submitter permission to stage sources and the builder permission to read sources and write logs. Pass the builder identity as the full Cloud Build service-account resource name shown above; an email alone is rejected. The CLI archives that exact commit, confirms the GAR repository enforces immutable tags and the version is unused, and asks Cloud Build to build a candidate image using only that bucket for source and logs. After checking remote `main` again, it adds the immutable version tag to the built digest, verifies the tag, and prints a JSON receipt with commit, version, build ID, and `image@sha256:...`. Record that digest in the system installation's version lock. If the command loses a response after publication, inspect GAR before retrying; the immutable tag will prevent overwriting an existing version. A Git tag may mark the checkpoint, but creating one does not trigger publication.

## Validation and limits

Run `cargo fmt --all --check`, `cargo clippy --locked --all-targets -- -D warnings`, and `cargo test --locked`. Tests use temporary bare Git repositories and mock external writes. Cloud Run, GAR publication, and WALGIT live paths require separately configured infrastructure and have not been exercised by the local suite. Checkpoint and acceptance HMAC keys must be kept in their respective trusted runtimes; Releases only verifies them and has no signing command. Cloud Build previews and explicit self-publication require a Dockerfile at the validated checkpoint. SQLite and the in-process promotion lock require one active Releases replica in this version.
