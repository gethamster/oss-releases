# Per-Run previews

Releases accepts a Horde-signed checkpoint for a validated Run. The service verifies the signature before invoking the preview builder. A checkpoint identifies a tenant, project, Thread, brief, Run, Git branch, exact commit, validation, and passed checks. The configured project supplies the Git remote, required checks, Artifact Registry image, and tenant-owned GCP project.

```mermaid
flowchart LR
    C[Signed Horde checkpoint] --> V[Verify identity and checks]
    V --> G[Fetch Run branch and detach exact commit]
    G --> B[Cloud Build with builder service account]
    B --> D[Record image digest and build ID]
    D --> R[Deploy digest to per-Run Cloud Run service]
    R --> P[Record preview URL]
```

The builder fetches the configured Run branch into a temporary repository and requires its head to equal the signed commit. It submits that checkout to Cloud Build with the configured builder service account and accepts only the digest reported for the requested Artifact Registry image. Cloud Run receives `image@sha256:...`; no request field can provide a preview image digest. The service name is derived from tenant, project, and Run identity, so later checkpoints for the same Run reuse its URL. Previews run as the configured low-privilege runtime service account and require authentication by default (`--no-allow-unauthenticated`).

The preview record binds the source commit and validation to the Cloud Build ID, image digest, Cloud Run URL, and state. It is written before building and again after the digest is known, before deployment. After deployment, Releases reads the service and its latest ready revision back from Cloud Run. It records the preview as ready only when both report Ready, the revision reports the exact built image digest, and it receives 100% of traffic; it reads the service again to catch a concurrent traffic change. If deployment or readback fails, retry reuses the saved digest. Before a newer checkpoint deploys to the same per-Run service, older ready previews are held so they cannot be promoted with a URL now serving a different image. A failed preview does not push or merge the Run branch.

Cloud Build, Artifact Registry, Cloud Run, and service-account impersonation must already be enabled and authorized in the tenant's GCP project. The builder service account needs the permissions and logging configuration required by Cloud Build and Artifact Registry; the deployer service account needs permission to update the preview Cloud Run service and describe it. The preview runtime service account should have only the application permissions needed for that preview. The release service must be able to impersonate the deployer. No Google Cloud authentication is initiated by the preview flow.

If the process stops after an external build succeeds but before its digest is recorded, a retry may submit that build again. Once the digest is recorded, retries do not rebuild it. A stopped or failed deployment is retried against the same digest and service name. The service does not infer successful deployment from an interrupted command; only a recorded ready state makes a preview eligible for promotion.

Public errors and persisted failure reasons use fixed categories such as source unavailable, build failed, and deployment or readback failed. Git and Google Cloud command stderr is not stored in preview records or returned through the API because it may contain sensitive material.
