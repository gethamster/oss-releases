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

The response and `GET /v1/releases/{idempotency_key}` return schema version 1, tenant/project/Thread/Brief/Run/branch/validation/preview IDs, accepting actor ID, state, accepted commit and digest, update time, and any hold or retry reason. Mutating and status routes require `Authorization: Bearer <RELEASES_API_TOKEN>`. Keep this token only in the trusted Adam backend; public clients and Signals do not receive it. Use the same idempotency key when retrying an uncertain response; a changed request under that key is rejected. `held` means the Run or `main` changed, the update cannot fast-forward, or policy blocked promotion. `retryable_failure` means an external operation failed and the same request may be retried. A release is `succeeded` only after Cloud Run reports the exact ready revision and image, all traffic targets that revision, and the service's HTTPS health URL succeeds.

The Git update uses an old-SHA lease after verifying ancestry. That makes the expected-head comparison atomic while guaranteeing that the update is a fast-forward. A source host that requires PR-only updates will reject the write; Releases does not bypass its policy. A completed Git update followed by deployment failure is retained as a retryable partial release. A Run branch moving after that Git update does not erase the accepted checkpoint or stop its deployment; a subsequent `main` move still requires operator reconciliation.

## Validation and limits

Run `cargo fmt --all --check`, `cargo clippy --locked --all-targets -- -D warnings`, and `cargo test --locked`. Tests use temporary bare Git repositories and mock external deploys. Cloud Run and WALGIT live paths require separately configured infrastructure and have not been exercised by the local suite. Checkpoint and acceptance HMAC keys must be kept in their respective trusted runtimes; Releases only verifies them and has no signing command. Cloud Build previews require a Dockerfile at the validated checkpoint. SQLite and the in-process promotion lock require one active Releases replica in this version.
