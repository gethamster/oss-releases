# Releases reference

The full service contract: configuration, every API, the managed build and
publication paths, and their limits. Start with the [README](../README.md) for
what Releases is and how to run it.

Releases promotes a reviewed Run checkpoint without creating a pull request or waiting for a GitHub push workflow. It accepts a Horde-signed validation checkpoint and an Adam-signed acceptance, checks the matching preview, creates a merge commit whose tree exactly matches the validated branch, moves `main` only when its expected head still owns it, and deploys the reviewed OCI digest. Local Docker Compose previews consume prebuilt artifacts; the existing Cloud Run preview builder remains available for compatibility.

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

An unenrolled native tenant may start `releases serve` with
`SYSTEM_SETUP_ONLY=1`. It listens only on a numeric loopback `RELEASES_BIND`
(default `127.0.0.1:8082`) without loading project configuration, opening a
database, or starting synchronization or deployment workers. `GET`/`HEAD` `/`,
`/healthz`, and `/setup/status` return HTTP 200 with `status: "setup_required"`,
`configured: false`, and `execution_enabled: false`. All other HTTP requests
return 503; `promote` and `native-exec` are also denied. SIGTERM and Ctrl-C stop
the standby server gracefully. Remove the flag (or set it to `0`) and restart
with valid ordinary configuration to enable Releases. Other flag values fail
closed. The normal requirement for at least one configured project is unchanged.

Install Rust 1.98 or newer and Git. Docker Compose targets require the Docker CLI with its Compose plugin; Cloud Run targets require the Google Cloud CLI. Copy `config.example.json` to a private path and edit its project mapping. Set `RELEASES_CONFIG`, `RELEASES_DB`, `RELEASES_API_TOKEN` (at least 32 bytes), `RELEASES_HORDE_ATTESTATION_KEY` (base64 of the shared 32-byte Horde checkpoint key), and `RELEASES_ADAM_ACCEPTANCE_KEY` (base64 of the separate 32-byte Adam acceptance key). Use `cargo run --locked --bin releases -- serve`; the default listener is `127.0.0.1:8082`, and `/healthz` returns 200. Set `RELEASES_BIND=0.0.0.0:8082` only behind an authenticated service boundary.

The Cloud Run project, region, service, image repository prefix, build identity, deploy identity, and Git remote come from operator-owned configuration. Clients cannot select arbitrary targets. `gcloud` uses service account impersonation; the runtime identity needs permission to impersonate the configured identities. The target application's health endpoint must use HTTPS.

## API

### Managed source reconciliation

The private settings API can run independently of legacy delivery and promotion:

```sh
releases managed-serve --database /private/releases.db --scopes /private/scopes.json
```

Add `--check` to the service's own arguments, with its environment, to ask a
binary whether it can serve this install before the service moves to it. The
command reads every file and setting the service reads when it starts, copies
the database schema (no rows) to memory and makes this binary's schema changes
there. It changes nothing and opens no port. It exits non-zero with one reason
line when a file, a setting or the schema is not what this binary needs. It does
not prove a schema change that depends on the rows. An install that follows its
track runs it before each switch.

#### System track inspection

The same private server can expose the installation-wide track overview with
`--system-tracks-config /private/system-tracks.json`. This is read-only and uses
a separate `RELEASES_SYSTEM_TOKEN` of at least 32 printable bytes, distinct from
`RELEASES_API_TOKEN`. Project credentials cannot access System tracks, and the
System token cannot access project APIs. Studio must authorize an installation
operator before forwarding this credential; it must never enter the browser.

The operator-owned configuration points to a pinned track inspector:

```json
{
  "command": ["/usr/bin/python3", "/opt/track-inspector/inspect-tracks.py"],
  "public_key": "/private/track-public-key.pem",
  "status_file": "/private/track-promotion/status.json"
}
```

`command` contains one executable path or an executable and script path, all
absolute. `status_file` is optional and, when supplied, points to the existing
automatic track controller's `work_root/status.json`. The inspector verifies the
published catalog using the public key; its own configured storage access stays
server-side. No request may select an executable, storage origin, or key.

`GET /v1/system/releases` returns the inspector's public projection: automatic
promotion policy, observation time, three published tracks, component versions
and artifact hashes, candidates, and promotion history. `GET
/v1/system/releases/candidates/{digest}` uses the same envelope for one candidate.
Candidate IDs are lowercase SHA-256 digests. Both endpoints require the separate
System bearer token and return `Cache-Control: no-store`. Responses omit unknown
inspector fields and never include private configuration or command output.
Releases refreshes the overview every 10 seconds and serves verified snapshots
up to 15 seconds old. Candidate requests and requests without a fresh overview
run the inspector directly.
Disabled or busy inspection returns 503, an invalid candidate digest returns
400, inspector failure returns 502, and a 30-second deadline returns 504. At most
two inspectors run concurrently, with a 2 MiB output bound. These endpoints do
not approve or promote releases; the existing controller retains automatic
promotion through Early release and General release.

The scopes file is an explicit list such as
`[{"tenant_id":"example-tenant","project_id":"example-project"}]`. Set the
existing `RELEASES_API_TOKEN` in the authorized service environment. The listener
defaults to `127.0.0.1:8083`; expose it only through the installation's private,
authenticated service boundary. Studio must authorize the project administrator
before forwarding requests and must keep the service credential out of browsers.

For Studio installations, `--enrollment-tenants /private/organizations.json`
accepts a JSON array of explicitly enrolled organization UUIDs. Projects use
that organization as `tenant_id` and their Studio UUID as `project_id`; existing
explicit scopes remain supported. `GET /v1/managed/projects` authenticates the
same service bearer and returns configured, admitted project identities for the
persistent controller. It never enumerates another tenant's configurations.

`GET .../{tenant}/{project}/capabilities` reports whether an operator-configured
publication destination exists. Enabling publication without one returns 409.

`GET` and `PUT /v1/managed/{tenant}/{project}/configuration` require that bearer
and an enrolled scope. `GET` returns the retained project configuration, or
`null` when none exists and managed releases are disabled. `PUT` accepts the
project configuration below and returns 204. A mismatched project is forbidden;
stale or conflicting configuration returns 409. Configuration contains source
metadata and credential environment names, never secret values. This API does
not dispatch builds or run source synchronization.

A stored configuration this binary cannot read returns 422 with
`{"error":"invalid_configuration","revision":<stored revision>,"message":...}`
and logs `ALERT releases invalid record: ...`. Only that project is affected; a
`PUT` of a complete configuration at a higher revision replaces it. Every record
table refuses a `record_json` that is not JSON text (`CHECK(json_valid(record_json)
AND typeof(record_json)='text')`). Opening an older database adds the check: a
BLOB that holds JSON is stored again as text, and any other unreadable row moves
to `<table>_invalid` with the same alert line.

To change only a project's mode, use the same API through the CLI instead of
writing the database:

```sh
RELEASES_API_TOKEN=... releases managed-project set-mode \
  --api http://127.0.0.1:17461 --tenant <tenant> --project <project> \
  --mode deploy   # or publish, build_only, disabled
```

It reads the configuration, writes it back with that mode at the next revision,
and prints the previous and new mode. The API's validation applies, and a
concurrent change returns 409; run it again to use the newest revision.

Every stored change of a project's configuration (a new revision from the API,
`set-mode`, or a command that writes the database such as `managed-claim`) is
kept in `managed_configuration_events`, in the same transaction as the change,
and logged as one `managed configuration of <tenant>/<project> changed by ...`
line. A replayed revision or a refused write is not a change. Each event has the
actor (`api_token` with the token's `sha256:` fingerprint, never the token, and
the caller's optional `x-releases-actor` header, which `set-mode` fills with the
operator and host; or `process` with the command and operating-system user),
`recorded_at`, `old_revision` and `new_revision`, `old_mode`, the new `mode`,
`publication` and `deployment` bindings and secret references (id and revision)
under `configuration`, and `changes`: each changed field's JSON path with its
value `before` and `after`. Fields named like credentials are redacted.
`GET /v1/managed/{tenant}/{project}/configuration/events?limit=20` (at most
100, same authorization) lists them newest first.

The same authorization applies to `GET /v1/managed/{tenant}/{project}/builds`,
which returns recent builds in reverse submission order. `limit` defaults to
20 and must be between 1 and 100. Controllers use `?pending=true` to obtain the
oldest unfinished builds matching current enabled project settings. Completed
history and superseded settings are excluded; a separate fenced claim still
decides whether a controller can execute a returned build. A pending page also
ends before 6 MiB of build records, and always holds the oldest build, so a page
shorter than `limit` does not mean that nothing else waits.
Build `state` is `queued`, `running`, `succeeded`, `failed`, or `superseded`.
The build list and `GET .../builds/{id}` report `superseded` for a queued build
that `?pending=true` no longer returns: its settings are no longer current, or a
newer build of the same branch is pending or succeeded. The state is derived
when read. The stored record stays `queued`, so the build reads as `queued`
again if every newer build of its branch fails. Clients must accept state
values they do not know.
To find builds for an older Source revision, pass `source_commit` with the full
commit SHA and `environment` with the exact build environment. Pass an empty
`environment` for the default environment. These filters apply together to
build history before the page limit. They cannot be combined with `pending=true`.
`GET .../builds/{id}` returns `build` and its
optional durable `result`, including check evidence and artifact/log metadata.
Its `publications` array contains the latest twenty destination attempts for
that exact build, keeping publication failures separate from build success.
These responses do not include artifact bytes, repository credentials, or
publication credentials.

### Release check results

A release check installs or runs a build for one deployment target and reports how
it went. Its result is one record per build and deployment target, kept with the
build and returned by `GET .../builds/{id}` as `build.check_results`, ordered by
deployment target. A build that no check reported on has no `check_results` and
reads as it did before. The record is level 1 of
`contracts/v1/release-check-result.schema.json` in oss-system: `schema_version`,
`tenant_id`, `project_id`, `build_id`, `deployment_target`, `status` (`running`,
`passed`, `failed` or `held`), `step` (the failing or holding step, `null` while
running or once passed), `runs`, `checker` and `updated_at`.

The check sends one report when a run starts and one when it ends:
`PUT /v1/managed/{tenant}/{project}/builds/{id}/check-results/{deployment_target}`
with the scope's managed bearer and a body that is level 1 of
`contracts/v1/release-check-report.schema.json`:

```json
{
  "schema_version": 1,
  "run_id": "release-check-2026-12-07T09:02:11Z",
  "status": "failed",
  "step": "native install: first start",
  "checker": "release-check"
}
```

`step` is required with `failed` and `held`, and absent or `null` with `running`
and `passed`. `run_id` names the run. A report with the `run_id` the record
already holds updates that run and counts once, so a report can be sent again
after an uncertain answer. A report with a `run_id` not seen before on that build
and target is a rerun: it replaces the status and step and raises `runs`. `running`
does not replace its own run's verdict, and a report of a run the record has moved
past changes nothing and does not raise `runs`. Reports carry no order, so Releases
knows only the runs it has heard from: a run whose first report arrives after a
newer run's counts as a rerun and replaces it, and when one run sends two verdicts,
the one that arrives last stands. Each answers 200 with the record as it stands. A `run_id`, `checker` or
deployment target of only spaces is refused. A build has one record per deployment
target, never a second verdict. The response is 200 with the record. A body that
breaks a level 1 rule returns 400, or 422 when a field or status is unknown, a
required field is missing or a value has the wrong type. A build the scope does
not have returns 404. None of these changes a record. The preparation bearer cannot report.

A check result is a fact about a build, like a controller observation. It does
not change the build's state, its publication, or any hold. The Studio that owns
the project reads it with the build.

To publish successful builds automatically, supply
`--publications /private/publication-targets.json` to `managed-serve`. The file
is an array of `{ "tenant_id": "...", "project_id": "...", "destination": ... }`,
where `destination` is one of the destination configurations described below. Each target must
have a unique enrolled scope. An artifact spool is required, and the project's
current mode must be `publish` or `deploy`. Without this file automatic
publication remains disabled.

Set `publish_artifacts_with_step: true` on an operator-owned target when the
same build also has a custom publication step. This publishes its retained
download archives to the configured destination while the step publishes OCI
images to their registry. The two destinations retain separate durable receipts.

The service checks for pending publication every five seconds, handling one
build per project and at most four projects concurrently. Publication has a
five-minute attempt deadline. Failed and uncertain uploads retry against the
same immutable object identities and retained build artifacts. A successful
publication is skipped on subsequent ticks; disabling or superseding project
configuration stops new publication attempts. The service drains its current
bounded publication batch on shutdown. Destination credentials remain in the
service environment and never enter build requests or sandbox workers.

To let build-only projects retrieve output, also set
`--artifact-spool /private/artifacts`. Authenticated callers can then download
`GET /v1/managed/{tenant}/{project}/builds/{id}/artifacts/{digest}`. Only artifacts
in a successful build result are available as dependency outputs. Verified log
records are also downloadable for successful or failed jobs, including superseded
preparations; this does not make failed outputs eligible for restoration. The server verifies retained bytes
before streaming and supplies their size, an ETag, and the matching
`x-content-sha256` or `x-content-sha384` header.
Publication credentials and a configured destination are not required.

The service reconciles configured projects every 30 seconds, with at most four
source reads in flight. `POST /v1/managed/{tenant}/{project}/reconcile` uses the
same authorization to request immediate readback. It accepts no source revision:
the configured branch determines the commit. Repeated hints and service restarts
reuse the same queued build. Missing or disabled configuration performs no source
read. This observer queues work; the controller/worker handoff below dispatches
and records execution separately.

Walgit's events bridge can send committed ref notifications to
`POST /v1/source/events`. Configure `RELEASES_SOURCE_WEBHOOK_SECRET` with at least
32 bytes and give Walgit's `events.webhook_secret` the same value. Releases verifies
the `X-Walgit-Signature` HMAC-SHA256 before parsing the JSON event array, bounded
at 2 MiB. Missing configuration returns 503 and invalid signatures return 401.
Branch creation and updates reconcile only enrolled Our Git projects whose
repository path and configured branch match. Source identities come from current
canonical readback through the existing admission contract. Duplicate or delayed
events reuse the existing build identity. A valid delivery returns 202 with
`scheduled_projects` as soon as the matching projects are selected; their
reconciles run afterwards, one at a time per project, and an event during a
running reconcile asks for one more pass. Walgit's sink waits only 10 seconds,
and a repository shared by many projects reconciles for longer than that. A
failed reconcile is logged and the 30-second observer retries it.

Managed releases are opt-in and independent of the promotion API below. A
trusted operator can reconcile one project's selected release branch with:

```sh
releases managed-reconcile --config /private/project.json --database /private/releases.db
```

The configuration names the source host, branch, source-controlled recipe, and
required checks:

```json
{
  "source": {
    "provider": "github",
    "tenant_id": "example-tenant",
    "project_id": "example-project",
    "repository_id": "123456789",
    "remote": "https://github.com/example/project.git",
    "branch": "main",
    "credential_env": "PROJECT_SOURCE_TOKEN"
  },
  "mode": "build_only",
  "revision": 1,
  "recipe": "ci/release.json",
  "platform": "linux/amd64",
  "required_checks": ["test"]
}
```

Omitting `mode`, or selecting `disabled`, performs no source read or dispatch.
Reconciliation retains the project configuration in the release database.
Increase `revision` whenever settings change, including when disabling releases.
Reusing a revision requires identical settings; stale processes cannot restore
an older enabled configuration. Dispatch checks the durable settings inside its
claim transaction, so disabling a project also blocks already-queued work.
For an Our Git source, use `provider: "our_git"` and its configured remote. Studio-managed Our Git also requires Source's
`source-approval` readback for the exact merged commit and tree. A branch push
without a retained Source approval cannot queue a build. Source performs merge
finalization independently of whether managed Releases is enabled.
Keep credentials in the authorized process environment, never in the URL or
configuration file. The source reader consumes `credential_env`; it does not
pass that credential to builds.

Reconciliation and GitHub synchronization retain Git objects beside the
database, or under `RELEASES_CACHE_DIR` when configured. Stop readers before
clearing this directory. Source copies are isolated by tenant, repository,
provider, canonical remote, branch and shallow or complete history. Projects
reading the same source serialize refresh and materialization under one
filesystem lock. Each reuse checks the branch with current credentials.
Pinned checkouts check membership in that fresh history, then require both
the exact commit and tree. A missing ancestor at a shallow boundary or an
unusable copy falls back to an authenticated fetch of the exact pin.

On an installation that serves its own Git repositories, set
`RELEASES_OUR_GIT_ROUTE=https://source.example/git/=http://127.0.0.1:8123/`
on the managed service and source synchronization service. Replace both
addresses with the installation's exact HTTPS prefix and authenticated
loopback smart HTTP listener. The listener must enforce the same repository
permissions and accept the same credentials. Only reads of literal
`owner/repository.git` paths use this route. The canonical remote remains
the credential broker identity and the fallback destination. Pushes keep
their configured destination.

Count journal events named `source_cache` by `request` and `result`.
A hit means the authorized branch tip is current. A miss needs a refresh.
A fallback means a direct read was needed, which can also happen on a
current branch when the requested pin is older. A route fallback retries
the canonical URL. Sum `source_transfer` events by `request` and `route`
using `pack_bytes` for received Git pack payloads. This excludes HTTP
framing, advertisements and local materialization. Git writes its pack
trace to a private temporary file only for the duration of the fetch. The
journal contains counts without credentials, source names or pack contents.
The scoped worker Git proxy applies the same route after build authorization.
It records streamed `response_bytes` for `worker_refs` and `worker_upload_pack`
separately because these include protocol framing. A connection or upstream
server failure can fall back before streaming starts. A denial is final.

Studio-created configuration uses `"credential_broker": "studio"` instead of
`credential_env`. Set `RELEASES_SOURCE_BROKER_URL` to Studio's private
`/internal/managed-releases` URL. The control service sends its
`RELEASES_API_TOKEN`, project identity, repository, and branch; Studio verifies
them against its selected Source and returns a short-lived, repository-scoped
GitHub App token. That token stays in control-service memory. Redirects are
rejected, and workers receive only the approved source archive. Configure one
credential mechanism per source.

Plain build values can be frozen in project configuration with `environment`
(a named environment, or an empty string for defaults) and `variables` (a JSON
object of uppercase names and string values, at most 32 KiB). Both participate
in build identity and claim admission. Empty defaults preserve existing build
identities. These fields are for plain values; credentials use the broker.

A recipe opts in by declaring `"variables_argument": "variables"`. Every build
and check function then accepts that string argument, whose value is one JSON
object. The runner passes it directly to Dagger without shell interpolation.
Recipes decide which container settings use those values. A recipe without an
argument declaration rejects a nonempty snapshot instead of silently ignoring it.
The component's own recipe accepts build variables and protects its cache and
execution paths from being overridden.

Dagger names every cache volume a module creates after the module's context
directory. Loaded over the whole source, that is a new name, and empty volumes,
for every commit. A recipe whose cache users never reuse stale output declares
`"releases": {"caches": "freshness-guarded"}` in its `dagger.json`. The runner
then loads its module from its recipe files only (`dagger.json`, its SDK source
directory, its includes and local dependencies) plus the build's cache scope
(tenant, project and branch), and passes default-path arguments such as `source`
from the full source. Its volumes persist until the recipe changes, and no other
tenant, project or branch can name them. An undeclared recipe keeps per-commit
caches: cold, never stale.

The component's own recipe declares `"releases": {"caches": "freshness-guarded"}`
in `dagger.json`, so its Cargo home and target volumes persist between builds of
one project and branch. Every cargo run goes through `scripts/cache-guard.sh`: it
holds a lock on the Cargo home, empties a volume over its bound (Cargo home
12 GiB, each target 40 GiB) and stamps the source newer than every cached output.
Git checkouts carry a 1970 mtime and cargo judges workspace crates by mtime, so
without that stamp a changed crate would look fresh and the previous commit's
binary would ship. The build also fails unless `releases` was written by this
run. `scripts/cache-guard-test.sh` shows the failure and the guard:
`docker run --rm -v "$PWD/scripts:/scripts:ro" rust:1.98.0-bookworm sh /scripts/cache-guard-test.sh`.

A recipe can also declare `"source_argument": "source-identity"` to receive the
admitted source record as JSON in each check and build. It contains the exact
commit and tree used by the worker, without repository credentials. Native
package recipes can use this identity when an exported tree has no commit
metadata; it cannot be replaced by a configured build variable.

GitHub sources also require read access to pull requests. GitHub must confirm
that the exact branch commit is a completed PR merge into that same repository
and branch. Open PRs, test merge commits, and direct branch pushes do not qualify.
Verified merge evidence is retained per source identity, avoiding another API
request for unchanged source. Independently configured Our Git continues to use its configured host's
approval and merge policy.

The command returns a durable queued-build record (or `null` when disabled or
when the GitHub branch has no eligible merge).
It records the actual branch commit, tree, recipe digest, configuration revision,
platform, and required checks. `queued_at` is set when the record is created,
`started_at` on the first claim, and `finished_at` when the build completes, as
Unix seconds. Records stored before those fields omit them. Stored build
records, source revisions and project configuration are read with unknown
fields ignored, including in their nested source, input and binding types, so
an older binary can read records written by a newer one. The artifact entries
of an artifact input, and stored results, leases, actions and publications,
still reject unknown fields. Request bodies and operator configuration reject
unknown fields at any depth. Repeated calls reuse the same record; an unmerged
thread branch is not observed. Reconciliation queues work; the controller and
worker commands below execute it without access to the legacy promotion API.

### Managed execution providers

`GET /v1/managed/{tenant}/{project}/execution` returns the broker's ordered
`connections` list and retains the first connection at the top level. Each
connection provides a `binding`, stable `capacity_key`, `concurrency` (1–32,
default 1), supported `platforms`, and its configured execution endpoints.
`null` means installation execution; an empty list means configured providers
are unavailable. Controllers try compatible ready connections in order and
send the chosen binding in `x-release-execution` on the existing claim request.

Releases authorizes that binding against the current project connections and
stored build platform. Build and action leases consume the same provider slots
across projects. Aliases for one host use the lowest slot limit in the project
connection list; operators keep that limit consistent across projects. A full
provider returns a null claim so the controller can try
the next one. Post-build actions use the executor platform, independently of
the retained artifact platform. For tunnels and hosted Dagger, repeating a
live operation recovers its original
assignment and token even after connection settings change. Expired work can
move to another provider, and the old token remains fenced. Build and action
details expose nonsecret `execution` identity and its `expires_at` lease time;
the assignment remains visible after completion without changing build identity.

#### Registered Mac builds

Studio offers a `registered_runner` connection for an active runner with a
project release grant. The binding is `runner:<runner_id>:<revision>` and the
shared capacity key is `runner:<runner_id>`. A new claim needs a free slot,
matching Darwin platform and `allow_releases: true`. One live operation can
resume its original lease while the machine is busy. After expiry, a fresh
operation UUID can reclaim the build until the next reconciliation pass.
A previously registered build cannot switch to a tunnel or local execution.

On each 30-second reconciliation pass, Releases fails a running Mac build
with `runner_lease_expired` if its lease is missing or expired. For live Mac
leases it checks Studio's project-scoped `runner-health` route through the
managed source broker. Enable this route for each project using registered
Macs. If the Mac no longer has release access, Releases fails the build with
`runner_access_revoked`. If the project's settings no longer allow the build,
Releases fails it with one of the `expired_` codes under
[Managed worker handoff](#managed-worker-handoff), even while its lease is live, because every call
for it is already refused. That ends the reservation. The Mac takes its next
build once it is done with the old one, or has stopped it because the
controller was silent for ten minutes. It never runs two.
The failed receipt and lease removal are atomic.
Offline Macs retain their grants. If health is unavailable or inconsistent,
Releases retries the check on the next pass. Lease expiry works independently
of Studio. A completed or reassigned build keeps its newer result or lease.

Releases checks the current grant and asks Studio for explicit
`registered_runner: true` source approval for the frozen repository, branch,
commit and tree of each input. Only accepted Our Git submissions qualify.
It asks for every Our Git source, also one read with `credential_env`, so
enable the `source-approval` route for each of these projects. Without an
answer the claim is refused.
A retained `artifact_inputs` build needs the same approval: its source, its
source inputs, and every build it used in turn. At most 16 builds may stand
behind one job, and Studio has 60 seconds for all answers.
A project with `follow_approved_source` builds the newest approved commit when
the tip of its branch is not approved for a registered Mac. It asks about the
newest 20 commits, counting a merge as one, and logs the commit it took and why.
When none is approved, `GET .../hold` gives the reason and no build is queued.
Only a `build_only` project for a Mac with an Our Git source may set it. It does
not look for approved versions of the build's source inputs.
Without this setting, a build of an unapproved tip stays queued until a new
approved commit replaces it.
Preparations, imports without accepted submissions, outside pull requests,
and sources without Studio approval cannot run on a registered Mac.

The trusted controller supplies `x-release-execution` throughout. After claim,
send `x-release-claim` on source and bundle reads, runner requests, artifact
uploads and completion. Renewal carries the token in its usual JSON body.
Keep both the controller credential and lease token off the Mac. Registered
assignments use the controller for transfer and cannot request direct storage
access or build secrets.

`POST .../builds/{id}/runner` takes a JSON request with `type` set to
`offer`, `input`, `poll`, `output` or `cancel` (8 MiB maximum per request or
response). Releases forwards the request to the scoped Studio broker with the
stored build, binding, operation UUID, Unix expiry and source commit. Studio
signs jobs and verifies Mac results with P-384/SHA-384. The controller verifies
the signed result before submitting output. Releases rechecks authorization
and verifies retained bytes before recording completion.

For these assignments, artifacts and logs carry `sha384`, and checks carry
`evidence_sha384`. Use the 96 lowercase hexadecimal characters of the SHA-384
digest in the upload URL. Missing, mixed and weaker digests are refused. A
revoked or expired lease cannot submit results. After an uncertain completion,
read the existing build receipt before attempting further work.

### Thread holds

`GET /v1/managed/{tenant}/{project}/holds` returns the holds in force on that scope,
as the Studio that owns the project serves them: level 1 of oss-system's
`contracts/v1/release-holds-read.schema.json` (`releases-release-holds`). Each hold
names a `track`, `release` (a build) or `rollout` of the scope, who placed it from
which thread, why, what ends it, and `expires_at`, a backstop. Releases keeps no
holds itself and takes none from a request body: it reads them through the source
broker and returns a read only when it is level 1 for exactly the requested scope.
Only the service token reads holds. It may ask for a project that `--scopes` does not
list, because a project that places holds need not be one Releases builds; the broker's
routes and the owning Studio decide. Every other route still answers 403 for that project.
Any failure to read the owning Studio, including a broker without the `holds`
route, answers 502, never 404. A controller that fails to read keeps the holds of its last good
read until each one's own expiry.

### Managed worker handoff

The trusted controller claims a build using current project configuration:

```sh
releases managed-claim --config /private/project.json --database /private/releases.db \
  --build BUILD_ID --worker WORKER_ID --output /private/claim.json > /private/build.json
releases managed-archive --config /private/project.json --database /private/releases.db \
  --tenant example-tenant --project example-project --build BUILD_ID \
  --output /private/source.tar
```

The claim file contains a lease capability and stays with the controller. Its
permissions are restricted to the owner. Retrying with that same file renews the
active lease and returns the same build request. An expired lease needs a new
claim file. A disabled project, completed build, or build already claimed by
another worker returns `null`; changed configuration rejects old queued work.
The worker ID identifies a dispatch operation. Repeating it recovers that
operation's live token even if the claim response was lost, without extending
its expiry. Inspect the recorded runtime operation before dispatching it again.
Do not dispatch a `null` response. A failure before the claim file is retained
can be recovered with that same operation ID; another operation must wait for
lease expiry.

An operator ends a queued or running build with
`POST /v1/managed/{tenant}/{project}/builds/{id}/abandon` and the Releases API
token. It is the way to stop a build that holds its provider and keeps failing
or retrying. The build becomes `failed` with code `abandoned_by_operator` and
its lease ends in the same transaction, so the provider's capacity is free for
the next build at once. The worker's next renewal is refused and its late result
is fenced, as for an expired lease, and the build is never claimed again. The
response is the build's receipt. Repeating the request returns the same receipt.
A build that already finished on its own answers 409 and is unchanged; an
unknown build answers 404. Worker and preparation-service credentials cannot
abandon a build. Releases logs `managed build abandoned by operator:
<tenant>/<project>/<id>`.

[Registered Mac builds](#registered-mac-builds) have their own lease and
revocation rules. For other workers, Releases checks every 30 seconds for
unfinished builds whose lease has expired and whose project settings no
longer allow them to run. Releases fails each such build and records the
worker as `releases`. The failure code identifies the reason.

- `expired_settings_changed`: the project now has another revision, mode or inputs.
- `expired_project_disabled`: the project is disabled.
- `expired_preparation_released`: its preparation request was released or replaced.
- `expired_source_input_withdrawn`: a project that supplies a declared source
  input is no longer enrolled or enabled.

Its lease row goes in the same transaction, so it holds no provider slot and
leaves the pending list. Except on a registered Mac, a settings change alone
leaves a live lease intact.
A controller can reclaim expired work that the settings still allow. Releases logs `managed build closed out:
<tenant>/<project>/<id>: <code>`.

Transfer only `build.json` and `source.tar` to the isolated sandbox, then run:

```sh
releases managed-execute --build /work/build.json --source-archive /work/source.tar \
  --artifact-spool /work/artifacts --dagger /usr/local/bin/dagger \
  --engine unix:///run/dagger/engine.sock --result /work/result.json
```

The worker requires Git and Dagger, but no repository credentials or release
database. It verifies the archive's tree against the approved revision, runs
required checks, exports artifacts, and retains bounded execution logs. A retry
with an existing result verifies retained bytes and does not rerun the recipe.
This command must run inside an authorized sandbox; it is not itself an
isolation boundary.

The worker owns each local SDK session until its child exits. On a post-spawn
failure or execution allowance expiry, it attempts to kill and reap the direct
child before returning. On Unix, it also signals the task-owned process group.
Cleanup errors do not replace the original failure. This does not prove that an
external engine or an accepted deployment has stopped.

Return `result.json` and the artifact spool to controller-owned storage, then:

```sh
releases managed-complete --database /private/releases.db --claim /private/claim.json \
  --result /private/result.json --artifact-spool /private/artifacts
```

Completion verifies artifact and log digests and records the result only while
the claim is current. Repeated completion returns the durable receipt. Worker
output cannot extend its lease. Execution and publication use separate commands,
so a publication retry does not rebuild successful artifacts. The private
service provides configuration and source polling; sandbox dispatch remains
the controller's responsibility.

Remote controllers can use the same scoped service bearer to call
`POST /v1/managed/{tenant}/{project}/builds/{id}/claim` with `operation_id` (a
fresh UUID for each dispatch operation) and optional `lease_seconds` (1–3600,
default 3600). A repeat of that operation returns its active claim without
extending the expiry. Another active owner, completed work, or disabled or
superseded configuration returns `null`. Claim responses have `Cache-Control:
no-store`; retain the token only in the trusted controller, never in the worker.

`POST .../builds/{id}/renew` accepts the current `token` and optional
`lease_seconds`, returning 204 on renewal or 409 for an expired or replaced
claim. The service clock determines lease validity. Before acting on a recovered
claim, reconcile its existing runtime operation so a lost response does not
launch duplicate work.

`GET .../builds/{id}/source` exports that build's retained revision as a tar
archive, with `x-source-commit` and `x-source-tree` headers. The server reads the
source using its own credential reference; Git control files and credentials
are excluded from the transfer. The worker independently verifies the tree.

Controllers return each artifact or log with
`PUT .../builds/{id}/artifacts/{digest}`, the service bearer, an
`x-release-claim` header containing the current fencing token, and an exact
`Content-Length`. Artifact and source transfers are limited to 2 GiB and five minutes. Source export and extraction stream through private files, and the worker verifies the complete Git tree. The service
verifies the size and digest and returns 204 only after immutable retention.
An expired or replaced claim returns 409; a byte mismatch returns 422. Repeating
a valid transfer reuses the retained bytes. Uploading bytes does not complete a
build or make unverified output downloadable.

After transferring every referenced artifact and log, send the worker's
`result.json` to `POST .../builds/{id}/complete` with the same service bearer and
`x-release-claim`. The service verifies the build identity, required checks and
retained bytes before recording the result. A replay returns the original
receipt for ordinary assignments. Registered completion requires a live lease.
An invalid result or stale fence returns 409. Execution reports are
limited to 65 logs of at most 4 MiB each and 2 GiB of output artifacts.
Publication remains a separate operation and reuses these retained bytes.

### Automatic dependency preparation

The trusted System source service can request preparation independently of a
project's release configuration with `POST /v1/managed/{tenant}/{project}/preparations`.
The body contains `source`, `revision`, `platform`, `preparation`, optional
`source_inputs`, and optional `retry`. `source` is the existing source binding
with `credential_broker: "studio"`; inline credentials and environment references
are refused. `revision` binds the exact currently observed default-branch commit
and tree. Preparation does not record merge approval or authorize publication.

`preparation` contains `workspace`, `ecosystem` (`python`, `node`, `rust`, `go`),
`fingerprint`, `base_image`, `implementation_sha256`, and the System-owned
`selection` and `runtime` objects. The selection repeats the workspace,
ecosystem and fingerprint; runtime binds the platform and base image. Matching
requests reuse their original build across source-only commits. A changed input
supersedes that workspace/platform's queued job. `retry: true` replaces only a
failed attempt. Optional `source_inputs` map names to exact `source`/`revision`
pairs in the same project, fetched through the authorized source broker.

A serialized `preparation` is at most 256 KiB, which is about 1,900 dependency
input files in `selection.inputs`, and the request body is at most 512 KiB. The
status of a request that is not taken says whether the same request can be taken
later. It can never be taken as sent with 400 (the scope or the credential
binding is wrong), 413 (the body is too large) or 422 (a field is unknown, or the
request is not valid; this is decided before any source is read). It can be taken
later with 502 (a source or its credential was not reachable, or the branch tip
has moved), 503 (the store is busy) or 500 (the store failed). A 502 carries a
JSON body `{error:"source_unverified",message,reason,broker_status}`: `reason`
names the failure and, for a credential broker call, the broker's HTTP status and
request path (never a query or credential); `broker_status` is that status or
`null`. Releases logs the same reason with the tenant and project.

`GET` on the same path returns current `{build,result,receipt_sha256}` entries.
`DELETE` removes current bindings, optionally restricted by `repository_id` in
the query. Add all of `workspace`, `ecosystem`, and `platform` to retire just one
repository slot; partial slot selectors are rejected. Discovery includes preparation scopes even with application Releases
disabled. Existing pending-build, claim, source, bundle, completion and artifact
endpoints serve preparation jobs. Superseded jobs cannot be claimed or selected.
A superseded job that has no result is removed when its slot is replaced or
retired, and when the service starts; a worker that holds a live claim can still
complete it, and a job with a result is always retained. Current preparation
status uses the current bindings.

The controller supplies `managed-execute --preparation-module /private/module.tar`.
This uncompressed tar contains the installed System Dagger module at its root.
The worker verifies its SHA-256 against `implementation_sha256`, safely extracts
it, and invokes its fixed `verify` and `build` functions with `platform`, explicit
customer `source`, and the frozen `preparation` JSON. The customer repository
supplies no executable recipe. The fixed `verify` function receives the checkout
and frozen JSON only. The `build` function also receives the verified bundle
directory as `source-inputs` when present.

Private and local base images use `--preparation-base-image /private/base.tar`.
The worker verifies that immutable controller-owned archive against
`runtime.base_archive_sha256` and passes it to `build` as `base-image`, without
registry credentials. Verification does not transfer the unused image into its
separate Dagger session. A local `sha256:`
image ID requires this archive. The installed module is capped at 64 MiB, base
archives at the existing 24 GiB environment allowance, and preparation output
at the usual 2 GiB combined limit. Controllers must reserve the staging space.

Preparation has no publication or deployment steps. Completed cache artifacts
can be reclaimed after their current binding and all retained artifact-input
references are gone and project workers are idle. Retirement is durable before
file removal, retains receipts/logs, and preserves already opened downloads.
New references and downloads of retired caches are refused. The observer retries
retirement after interruptions. System authorizes thread restoration against its
current source binding before accessing these private service endpoints.

The observer also collects unreceipted canonical artifacts, but only in a known,
fully settled project scope. Known means a configured project, a current
preparation binding, or a historical preparation build with its source and result.
Unknown scopes remain untouched. Every build must have a terminal receipt, no
build or action lease can remain, and each current action must match its terminal
stored attempt. Expiry, revocation, or supersession alone does not permit deletion.
Missing or malformed evidence prevents the scan. Unfinished history can block
this collection indefinitely.

This scan preserves every receipt output and log, including retired outputs,
historical and current Build/Project artifact inputs, and every action attempt's
outputs and logs. Receipt-backed readers need no extra guard. Only unrooted
canonical regular files in the service-owned tenant/project spool qualify.
Temporary files, foreign scopes, noncanonical entries, directories, and symlinks
remain untouched. One SQLite IMMEDIATE transaction covers ownership, settlement,
the root snapshot, and every unlink. Admission and root writes use the same
authoritative database. This assumes a service-owned spool, not arbitrary writers
or another database sharing its files. Interrupted scans retry through the observer.

This collector does not change ordinary receipt-owned retirement or repair its
separate commit-to-unlink same-digest reuse race. Removed path bytes do not prove
physical disk reclamation.

### Managed artifact publication

Publish a completed managed build separately from execution:

```sh
releases managed-publish --config /private/destination.json \
  --database /private/releases.db --artifact-spool /private/artifacts \
  --tenant example-tenant --project example-project --build BUILD_ID
```

The build must have succeeded with its required evidence and have `publish` or
`deploy` mode. The destination file contains metadata and credential references:

```json
{
  "endpoint": "https://s3.example.com",
  "bucket": "private-artifacts",
  "region": "us-east-1",
  "prefix": "releases",
  "access_key_env": "ARTIFACT_ACCESS_KEY",
  "secret_key_env": "ARTIFACT_SECRET_KEY"
}
```

Credentials belong to the publication process, outside the build sandbox. S3
and R2 endpoints must support atomic `If-None-Match: *` object creation. This
uploader streams files up to 2 GiB with bounded memory and verifies uploaded
bytes. Files above 16 MiB use 8 MiB multipart uploads with a conditional
create-only completion. The endpoint must enforce that completion precondition.
Failed or losing attempts abort their uploaded parts; retries reconcile committed
objects and never overwrite them. Publication does not request public access.
Publication identity, success, and failure are durable and separate from the
build result. Retrying the command reconciles immutable objects without running
Dagger. The artifact spool must remain available until publication completes.

For GitHub Release assets, select an existing release instead:

```json
{
  "repository": "example-owner/example-repository",
  "release_id": 123,
  "token_env": "GITHUB_PUBLICATION_TOKEN"
}
```

The credential needs repository Contents write permission. `token_env` accepts
the same token or GitHub App installation reference as a GitHub connection's
`credential_env`. The same destination
works with `managed-publish` or the automatic publication configuration. It does
not require a GitHub Actions build. The publisher never creates or changes a Git
tag, creates a release, changes repository visibility, or deletes an asset.
Names contain each artifact digest; retries inspect existing assets and download
their bytes before accepting them. A conflicting or incomplete asset fails the
publication and remains available for operator inspection. Successful publication
and failed publication retain separate status from the original successful build.

### Promotion API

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

The Adam acceptance is a separate signed JSON payload with the same tenant, project, Thread, Brief, Run, branch, commit, validation ID, preview ID, and digest. It also carries `decision: "accept"`, actor ID, and RFC3339 acceptance time. Its signature covers `adam-run-acceptance-v1\0` plus the exact decoded bytes. Releases rejects absent, invalid, rejected, or mismatched acceptance before any Git write.

For Studio-owned work, configure `RELEASES_STUDIO_ACCEPTANCE_KEY` (base64 of a dedicated 32-byte key) together with `RELEASES_STUDIO_PROJECTS_JSON` (an array of `[tenant_id, project_id]` pairs already present in the project configuration). Those scopes require `studio-run-acceptance-v2\0` signatures and reject legacy Adam proofs. The v2 payload additionally binds issuer `studio`, schema version 2, organization, positive policy revision, expected main head, immutable document/checkpoint versions, and approval decisions. Studio checks live policy and reviews before signing and again at dispatch. Other projects retain their v1 behavior. Signing keys and promotion credentials remain in trusted services; browser clients receive neither.

The response and `GET /v1/releases/{idempotency_key}?tenant_id=<tenant>&project_id=<project>` return schema version 1, tenant/project/Thread/Brief/Run/branch/validation/preview IDs, accepting actor ID, state, accepted commit and digest, update time, and any hold or retry reason. Idempotency and status lookup are scoped by tenant and project; the same caller key may be used in another project without collision. Mutating and status routes require `Authorization: Bearer <RELEASES_API_TOKEN>`. Keep this token only in the trusted Adam backend; public clients and Signals do not receive it. Use the same idempotency key when retrying an uncertain response; a changed request under that key is rejected. `held` means the Run or `main` changed, the update cannot fast-forward, or policy blocked promotion. `retryable_failure` means an external operation failed and the same request may be retried. A release is `succeeded` only after Cloud Run reports the exact ready revision and image, all traffic targets that revision, and the service's HTTPS health URL succeeds.

The Git update uses an old-SHA lease after verifying ancestry. That makes the expected-head comparison atomic while guaranteeing that the update is a fast-forward. A source host that requires PR-only updates will reject the write; Releases does not bypass its policy. A completed Git update followed by deployment failure is retained as a retryable partial release. A Run branch or `main` moving during the Git update holds deployment for reconciliation. Git updates are not rolled back with force pushes. Branch-first sources use smart HTTP atomic receive-pack: one transaction asserts the unchanged Run ref and advances expected main to the merge commit. Sources without atomic support hold promotion. After this transaction, a subsequent branch or main change still holds deployment for reconciliation.

## Recover an existing held release

Normal promotion retries return a cached `held` or `succeeded` record. After correcting an operator-owned source or deployment configuration, a trusted operator may explicitly send `POST /v1/releases/{original_idempotency_key}/recover` with the **unchanged original release request** and the existing private bearer token. The path key must equal the body key. Recovery requires the same tenant/project, request hash, and a persisted Held state event; it cannot create a replacement release or substitute a new acceptance, checkpoint, digest, or expected main.

Recovery re-verifies the original signatures against current configured keys, acceptance bindings, required checks, preview, artifact provenance, source refs and atomic protocol. Studio acceptance remains the original immutable signed review; this endpoint does not grant user permission or create a new product approval. Its recorded policy revision is checked by the existing acceptance contract, not an online policy lookup. The operator must retain the appropriate owning-service authority.

Before any Git effect, Releases appends a stable `release.recovery_requested` event derived from the original request and Held witness. The original Held event remains readable. Recovery first observes current refs and the saved deterministic merge identity. An unknown push result must be reconciled against that identity; it never uses a replacement key or blindly repeats a push. Changed main or Run refs hold promotion, including a Run-ref change during the atomic receive transaction. A successful recovery replay returns the original success without another Git write or deployment. The service still requires one active promotion replica.

## Release events

Each release state change is written to the same SQLite transaction as its release record. `GET /v1/events?tenant_id=<tenant>&project_id=<project>&cursor=0&limit=50` returns `{events, next_cursor}` for that tenant and project in insertion order, with a maximum page size of 100. Pass `next_cursor` with the same scope on the next request; replaying a cursor returns the same event IDs. Events from other projects never enter the page or its cursor calculation. Each event uses the system v1 envelope, `event_type: "release.state_changed"`, and includes tenant, project, Thread, Brief, Run, branch, commit, artifact digest, release ID, idempotency key, state, and reason. The endpoint requires the private Releases bearer token and is intended for Adam's backend, not public clients.

## Publish the Releases image explicitly

The native publisher submits an explicit Cloud Build configuration with a digest-pinned Docker builder and `DOCKER_BUILDKIT=1`, so the repository Dockerfile can use its cache mounts. The configuration lives outside the archived source; the candidate tag, image digest verification, explicit service accounts, and scoped source/log bucket remain part of the publisher contract.

The Releases service has no GitHub-triggered publish or deploy workflow. An operator invokes the native CLI after the selected commit reaches `origin/main`. Configure a GAR Docker repository with **immutable tags** and the required Cloud Build and Artifact Registry permissions, then run:

```sh
cargo run --locked --bin release-image -- \
  --commit-sha "$(git rev-parse HEAD)" \
  --version v0.1.2 \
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

Run `cargo fmt --all --check`, `cargo clippy --locked --all-targets -- -D warnings`, and `cargo test --locked`. Tests use temporary bare Git repositories and mock deployments; recovery tests exercise real smart HTTP receive-pack with lost receipts and moved refs. Cloud Run, GAR publication, and WALGIT live paths require separately configured infrastructure and have not been exercised by the local suite. Checkpoint and acceptance HMAC keys must be kept in their respective trusted runtimes; Releases only verifies them and has no signing command. Cloud Build previews and explicit self-publication require a Dockerfile at the validated checkpoint. SQLite and the in-process promotion lock require one active Releases replica in this version.

## Docker Compose target

A project chooses one deployment target. Omit `cloud_run` and set `docker_compose` for local operation:

```json
{
  "tenant_id": "local",
  "project_id": "hello",
  "git_remote": "http://walgit:8080/local/hello.git",
  "main_branch": "main",
  "required_checks": [["cargo", "test", "--locked"]],
  "allowed_image_prefix": "registry:5000/local/hello",
  "docker_compose": {
    "daemon_url": "tcp://sandbox-docker:2375",
    "project_name": "local-hello",
    "service": "app",
    "port": 17420,
    "preview_port": 17430,
    "container_port": 8080,
    "health_host": "sandbox-docker",
    "preview_url": "http://localhost:17430",
    "health_path": "/health",
    "volume_name": null
  }
}
```

Build the local service image explicitly with `docker build --target local`, supplying `SOURCE_COMMIT` and `SOURCE_TREE` build arguments. This target contains the Rust executable, Git, and Docker/Compose, without the Google Cloud SDK or runtime compiler. Locked Cargo caches persist between builds. Unqualified Docker builds retain the existing Cloud image target.

The daemon is installation-owned and private. Host-global Docker sockets are rejected. Its published application ports must be routed to loopback by the outer installation. `preview_url` is the public loopback origin shown in Discover; `health_host` is the private daemon hostname used for probes. `volume_name`, when present, mounts one Compose-scoped persistent volume at `/data`; previews use a separate volume. Configuration is operator-owned, so agents cannot select ports, mounts, or deployment targets. No GCP credentials are required.

The signed checkpoint must include `tree_sha`, `expected_main_head`, `artifact_digest`, and `build_id` alongside the existing identity and checks. The builder labels the image with `org.opencontainers.image.revision` set to the built commit and `sh.horde.tree` set to the validated tree. Release pulls that immutable digest and verifies labels before deployment, then verifies the running container's actual image ID and application health. Neither preview nor promotion runs a build command.

Initially, each local project has one stable preview slot. Another Run cannot replace that slot until its owner has successfully released. Later checkpoints on the same Run may replace it; older previews are held before deployment begins. Failure keeps the preview identity, digest, and feedback available for repair.

Release records and event payloads add `validated_tree_sha`, `expected_main_head`, and `merge_commit_sha`. `commit_sha` always identifies the original built checkpoint. The deterministic two-parent merge commit preserves the validated tree and original artifact digest, and its identity is saved before the Git write so a lost response can be reconciled. A checkpoint must already include expected main as an ancestor; conflicts must be repaired and validated on the Run branch before promotion. Old records remain readable through optional added fields. New signed-tree promotion requires `atomic_git_http`; the smart HTTP server must advertise atomic and report-status support. `git_bearer_token_env` names a private token environment variable, consumed without putting its value in command arguments. Legacy checkpoints without a tree retain the previous Git CLI adapter, whose main-head lease cannot atomically assert the separate Run branch.

Tests mock Docker and use temporary Git repositories. They verify that no Docker build command runs, incorrect source labels are rejected, merge trees match accepted checkpoints, moved heads and protected Git branches hold promotion, and deployment retries reuse the original digest and merge identity. Live Docker, WALGIT, and full-system acceptance are separate installation checks.

Operator configuration may bind the application environment with `docker_compose.runtime_env`, for example `{"TENANT_TOKENS_JSON":"SIGNALS_PREVIEW_TENANT_TOKENS_JSON", "DATABASE_PATH":"SIGNALS_PREVIEW_DATABASE_PATH"}`. Values come from those named private Release process environment variables, never from checkpoints or Git configuration. Only `TENANT_TOKENS_JSON`, `CLICKHOUSE_URL`, `DATABASE_PATH`, `LISTEN_ADDR`, and `PORT` are accepted as application keys. Missing values hold deployment before creating containers. The generated temporary Compose file has private permissions and is removed afterward. Use a separate preview volume and scoped preview tokens when testing stateful components such as Signals.

Release also sets `IMAGE_DIGEST` to the reviewed full image reference and `BUILT_COMMIT` to the original built commit for runtime identity endpoints. Application environment mappings cannot override either value.

## Optional GitHub interoperability

Keep `git_remote` pointed at WALGIT and add a project connection only when needed:

```json
"github": {
  "repository": "owner/repository",
  "base_branch": "main",
  "credential_env": "RELEASES_GITHUB_TOKEN",
  "enabled": false
}
```

The connection is disabled by default. An enabled connection requires its credential environment variable at startup. Use a repository-scoped credential with Git contents read/write and pull-request read access. Credentials stay in environment-backed HTTP headers.

A GitHub credential environment variable (`credential_env` here, `token_env` for
GitHub Release assets) holds either a token or a GitHub App installation
reference `github-app:<app id>:<installation id>:<absolute private key path>`.
For a reference, Releases signs an App JWT with the key file, exchanges it for
an installation token, caches the token in the process and mints a new one
when less than 20 minutes remain. Startup checks that the key file is a
readable RSA key; the key itself never appears in the environment. Grant the
App Contents read/write, Pull requests read and Metadata read, plus Workflows
read/write when mirrored commits change `.github/workflows`. Changing a registered repository or base branch requires an explicit database/configuration migration; pending publication records cannot be silently retargeted.

The serve worker polls every 60 seconds in its own thread. It archives all branch heads and open PR heads as `refs/heads/imports/github/<sha256(source-ref)>/<commit-sha>` and retains prior objects after rewrites or deletions. The reserved moving alias `refs/heads/upstreams/github/base/<base-branch>` follows the current GitHub base, including rewrites, and disappears when that base disappears. Import never advances WALGIT main or launches a Run. Horde consumes the alias at Run preparation boundaries.

After deployment health succeeds, the same SQLite transaction that saves release success inserts a publication job. The worker publishes only the recorded release commit to the configured GitHub base. It never forces GitHub refs or deploys imported commits. Publication preserves full ancestry. Divergent GitHub changes, missing base branches, and branch-protection rejection hold publication without changing deployment success. Later descendant releases can resolve older held publication. Transport failures use bounded exponential retries; authenticated manual retry resets the budget. Remote refs are inspected before retrying uncertain or partially successful writes.

`GET /v1/sync?tenant_id=<tenant>&project_id=<project>` returns schema version 1, exact scope, enabled status, observations, and publications. `POST /v1/sync/<release-id>/retry` uses the same query scope and returns that status as JSON with HTTP 202. Both require the existing Releases bearer token and a registered exact tenant/project pair. This API is a trusted internal service boundary; Adam enforces end-user project authorization before proxying requests. Publication states are separate from release states: `pending`, `published`, `retryable_failure`, and `held`. Per-project database claims expire after 120 seconds, renew every 15 seconds, and fence Git operations and database commits against stale owners. The existing single active promotion-replica requirement remains.

Local host Docker and verified native process targets are documented in [deployment profiles](deployment-profiles.md).


## Request telemetry

Set `OTEL_EXPORTER_OTLP_ENDPOINT` to the private Signals ingestion origin and
`SYSTEM_TELEMETRY_TOKEN_FILE` to a regular mode-0600 file containing a producer
credential. Use a dedicated `delivery` scope credential for Releases, bound to
the installation's tenant/project/environment. The HTTP server exports request
method, matched route, response status, and duration through a bounded asynchronous
queue. It does not export request bodies, credentials, or acceptance keys.
Export failures are reported on stderr and do not interrupt release operations.

Managed build and action transitions also retain semantic observations in the
Releases SQLite database. These include queue waits, execution attempts, terminal
outcomes, and sanitized failure diagnostics even when the API returns HTTP 200.
Set `PLATFORM_TELEMETRY_ORIGIN`, `PLATFORM_TELEMETRY_WRITE_KEY_FILE` (mode 0600),
`PLATFORM_TELEMETRY_RELEASE`, and `PLATFORM_TELEMETRY_TRACK` to report closed
minute windows centrally. `PLATFORM_TELEMETRY_CA_FILE` accepts a private CA bundle
when required. Use a dedicated enrollment for the Releases service. Sealed
windows remain unchanged until acknowledged, and retries reuse their data.
Idle minutes still report availability. A window that outlives the receiver's
24-hour acceptance period records `telemetry.report_expired` and releases later
windows for delivery.

Worker completion bodies may include `diagnostics` and `timings`. Diagnostics
contain `code`, `error_type`, and a sanitized `message`, with optional
`source_file`, `source_line`, and `cause`. Timings are nonnegative seconds for
`source_transfer_seconds`, `execution_seconds`, `artifact_retention_seconds`,
and `total_seconds`. Post-build controller work uses
`POST /v1/managed/{tenant}/{project}/builds/{id}/observations` under the existing
build authority. Its body contains a stable UUID `operation_id`, `phase`
(`build`, `publication`, or `deployment`), positive `attempt`, `outcome`
(`success` or `error`), and optional diagnostics and timings. Reusing an
operation ID with different data is rejected. These observations do not alter
the build or its publication state.

### Managed build secrets

Managed project and build configuration can include `secrets`, a map from names
to opaque `{ "id": "<UUID>", "revision": 1 }` bindings. Those identities participate
in the build ID. Values are resolved only for a currently authorized running
build with a live lease, through `POST .../builds/{id}/secrets` and its
`x-release-claim` header. The credential broker uses the configured Studio source
broker origin; neither control records nor ordinary settings responses carry bytes.

A Dagger recipe declares `secret_arguments` (bound name to Dagger argument) and
`secret_versions_argument` (public binding metadata). The function arguments
receiving bytes must be Dagger `Secret` values. Use the public versions input in
secret-dependent work so rotation invalidates cached results. The Linux worker accepts
values via `--secrets-stdin` and anonymous memory-backed descriptors, keeps logs in
memory until redaction, and never writes secret input files to its persistent cache.
Unbound or missing names fail before execution. macOS secret injection is not enabled.

### Source-controlled publication and deployment

Project and build configuration may include independent `publication` and
`deployment` binding objects, each containing `variables` and versioned `secrets`.
A configured `publication` selects the source recipe function instead of the
installation's built-in destination. `deploy` mode requires a deployment binding;
it runs after verified build success and successful publication.

The recipe declares a `publication` and/or `deployment` object with `function`,
`variables_argument`, `secret_arguments`, and `secret_versions_argument`. The
function also receives `artifacts: Directory` and `execution: String`. The JSON
execution context binds the stable `operation_id`, attempt, build, exact source,
and artifact digests and sizes. Use the operation ID to reconcile an uncertain
external effect before retrying.

The controller polls `/v1/managed/{tenant}/{project}/actions`, claims the action,
and resolves only that phase's secret bindings under its lease. Separate attempt
records preserve publication and deployment failures. Retried steps consume the
existing build artifacts and never rerun its build or required checks. These
steps do not modify the existing release-track promotion protocol.

### Native worker adapters

A trusted operator can select a native worker adapter through `--dagger` and
a `native://` engine URI. The adapter implements the same named check/build
invocations and directory export contract. This permits native macOS compilation
under the managed controller while retaining exact source verification, bounded
logs, result locking, required checks, artifact hashing, and publication retries.
Only enroll reviewed source on a native worker: the adapter is not a sandbox.
Its executable, toolchain, and cache location belong to operator configuration;
source cannot choose the worker or access the controller's credentials.

### Source inputs a recipe declares

A build that needs another repository of the same tenant names it in its own
source. The recipe lists each input under `source_inputs`, with the HTTPS URL by
which the source names the repository and the file that already holds its
commit:

```json
"inputs_argument": "source-inputs",
"source_inputs": {
  "sdk": {"repository": "https://github.com/example/sdk.git", "lock": "apps/agent/Cargo.lock"},
  "controller": {"repository": "https://git.example.com/team/controller.git",
                 "file": "distribution/pins.json", "pointer": "/controller/commit"}
}
```

`lock` is a lock file that writes a Git dependency as its URL, an optional
query, `#` and the full commit, as Cargo, uv, npm, pnpm, Yarn and Bun do. Every
entry for the repository must name the same commit. `file` is a JSON file, and
`pointer` is the JSON Pointer of the full commit in it. Each file is read at the
build's own source commit and may hold 8 MiB.

At each reconciliation Releases reads the commit, finds the enabled project of
the tenant whose `source.remote` or `source.aliases` is that URL (a trailing
`.git` does not matter), and requires the commit to be on that project's branch
and accepted by its source approval. The resolved revision is frozen into the
build with the configured inputs and is part of its identity; the build record
lists the names in `declared_source_inputs`. The project that supplies an input
must still be enrolled and enabled when the build is claimed. A dependency bump
is therefore one change in the repository that names the commit, and no project
setting holds a commit. A declaration replaces a `source_inputs` setting of the
same name.

`source.aliases` holds up to eight other HTTPS URLs by which code names a
project's repository. Set it once, on the project of the repository, when a lock
file names a URL that is not the project's remote.

A build is not queued when a declared input cannot be resolved: the file or the
commit is missing, the lock names two commits, no enabled project has the
repository, the commit is not on the branch, or the approval does not accept it.
`GET /v1/managed/{tenant}/{project}/hold` then returns `since`, `source_commit`
and a `reason` that names the input, the commit and the next step, and the
service log has the same sentence once. The response is `null` when nothing is
held. Reconciliation repeats every 30 seconds, so the build is queued without
another change after the commit reaches the branch.

### Pinned source inputs

Use a project setting only for an input that the source does not name. With
`follow_source_inputs`, each configured input follows the tip of its project's
branch when a build is queued.

A managed project's optional `source_inputs` maps input names to exact
`MergedRevision` records from other enrolled projects in the same tenant. The
complete map participates in the build identity and must still match the current
project configuration when claimed. Reconciliation checks each input through
its owning source's existing approval policy; a missing enrollment, disabled
project, or unapproved revision cannot admit the build. Source credentials remain
in the owning control service. Names are lowercase letters, digits, and hyphens;
`source` is reserved for the build's own repository.

`GET .../builds/{id}/source-bundles/{name}` streams the named input as a
self-contained Git bundle with reachable history, preserving its original commit and tree. `source`
selects the build repository. Export checks both project scopes, the current
configuration, and the source approval policy. Repository configuration and
credentials are excluded. The response uses the same immutable identity headers
and 2 GiB transfer bound as source archives. A recipe declares
`inputs_argument` for its Dagger Directory argument. The worker receives
`--source-inputs /private/inputs`, reopens every bundle, checks its commit and
tree against the frozen build, and passes a private directory containing only
`source.bundle` and the named input bundles. Restoration uses Git clone and verifies graph connectivity; incomplete shallow exports are rejected before transfer. The combined bundle size is limited
to 2 GiB. A missing or mismatched input fails before recipe execution.

### Retained component inputs

A project's optional `artifact_inputs` maps names to `project_id`, `build_id`,
`receipt_sha256`, and selected artifact records (`name`, `size` and either
`sha256` or `sha384` as recorded by the producing build). The
referenced build must have succeeded in the same tenant, and every selected
record must match its immutable result. References to unfinished builds, other
tenants, changed receipts, or changed bytes are rejected. The references are
part of the assembly build identity; the selected components are not rebuilt.

The receipt digest covers compact, recursively key-sorted UTF-8 JSON containing
exactly `build` and `result` from the authenticated build detail. Arrays preserve
their order. `artifact_input_receipt` produces these canonical bytes. These are
internal build receipts; signed distribution and qualification requirements
remain separate.

The recipe declares `artifact_inputs_argument` for a Dagger Directory argument.
The trusted controller supplies `--artifact-inputs DIRECTORY` to the worker,
which verifies receipts and artifact bytes before executing any recipe. Each
named directory contains `receipt.json` and the selected files under
`artifacts/`. Inputs have a combined 2 GiB bound and are copied and hashed in
bounded chunks. Source and registry credentials are not part of the input.

### Managed source mirrors

`releases managed-sync --config /private/source-mirrors.json --database
/private/releases.db` runs the existing fenced GitHub importer and publication
outbox for independently managed Our Git projects. It repeats 60 seconds after
each pass ends. Add `--once` for one pass.
The file lists `{ "tenant_id", "project_id", "source_credential_env", "github" }` entries, where `github`
is the existing repository/base-branch/credential-environment configuration.
Each project must already have an operator-configured Our Git source, using
its read credential or the Studio credential broker. `source_credential_env`
names the separate source writer used to retain imported GitHub refs; builds
keep their read-only access.
Keep one complete mirror configuration per database.

The database records each project's GitHub repository and base branch, and a
pass refuses a configuration that names another one. After a GitHub rename or
transfer, stop the synchronizer, run `releases managed-sync-migrate --database
/private/releases.db --tenant <tenant> --project <project> --from <owner/old>
--to <owner/new>`, then change the file and start it again. The command refuses
while a synchronizer holds the project's claim (up to 120 seconds after an
unclean stop). The outbox and retained history are keyed by project and carry over.

Imported branches and pull requests never advance source main. For a
Studio-brokered source, the mirror reads the current revision and requires the
Source service's exact repository, branch, commit, and tree approval before
queuing that revision in the existing GitHub outbox. This also exports approved
source-only projects without requiring an artifact build. Source ancestry and
branch protection still govern writes; an unapproved revision is never exported.

Independently configured hosts retain publication-based export: a successful
artifact publication for a successful build matching current enabled project
settings queues its exact source commit for GitHub.
Build-only, failed, unpublished, disabled, or superseded work cannot use that
publication path. Both paths use the durable outbox; synchronization never
rebuilds or deploys artifacts.

A dedicated installation preparation service can run `managed-serve` with an
empty scopes file and `RELEASES_PREPARATION_TOKEN`. Its source broker must point
to that installation's Studio. Use a unique token per installation; never share
it across tenant Studios. Preparation requests retain actual organization and
project identities and are checked against the linked source before accepting
initial revisions. The token permits only preparation status, source, leases,
receipts, and artifact transfer; application configuration and actions retain
their existing scope authorization. On a dedicated service, set
`RELEASES_API_TOKEN` to the same unique token for source-broker authentication.

The preparation DELETE path accepts `repository_id` alone or the complete
`repository_id`, `workspace`, `ecosystem`, `platform` tuple; incomplete workspace
selectors are rejected. Frozen source inputs include a matching `<name>.json`
revision record alongside each verified `<name>.bundle`.

### External engine connections

`managed-execute` and `managed-action` accept `--engine tcp://127.0.0.1:PORT`
(or IPv6 loopback) for an operator-owned authenticated tunnel to a standard
Dagger engine. Non-loopback plaintext TCP endpoints are refused. Dagger retains
ownership of input synchronization, secret transfer and output export. The
controller keeps the source snapshot and result spool on the Releases host.
`native://` explicitly invokes the configured native adapter with the existing
command-line contract; it does not launch a Dagger SDK session. Native execution
accepts secret-free build/check jobs only.

Set `RELEASES_BUILD_TRANSFER_URL` to the reachable Releases HTTPS origin and
`RELEASES_BUILD_STORAGE` to a private `S3Destination` configuration to enable
direct transfer for external Dagger builds. The controller obtains a build-scoped
capability from `POST .../builds/{id}/transfer` under its current claim and passes
it through worker stdin. Dagger checks out the frozen Git commit through the
read-only Releases Git endpoint, verifies its tree, and creates any required
source bundles on the engine. Repository credentials remain in Releases.

Dagger uploads outputs directly to object storage using object-specific signed
PUT URLs. Releases verifies their sizes and SHA-256 digests before retaining
them and accepting completion. `POST .../transfer/retain` reads the uploaded
object back within 60 seconds, so it answers before an edge proxy cuts the
waiting request (Cloudflare does at 100 seconds). A storage read that delivers
no bytes for 15 seconds starts again; one still stalled when that time runs out
returns 503. A retry whose artifact is already retained returns at once.
Transient upload failures retry the same managed
operation and reuse Dagger's completed build work.

Releases writes one JSON line to its journal for each transfer request
(`"event":"build_transfer"`): a request id, Cloudflare's `cf-ray` when present,
the route, tenant, project, build, the artifact's name, size and digest, the
milliseconds spent in each phase, and the outcome. Retain records `body`,
`auth`, `reuse_check`, `fetch` (with attempts and stalls), `spool` and its
reading, hashing, writing and syncing time, and `recheck`. A request the client
abandons logs `"outcome":"interrupted"` with the phase it was in. Credentials
and other request headers are never logged. Capabilities expire with the
claim. Storage credentials remain in Releases. Publication and deployment
actions obtain their input artifacts through signed GET URLs, preserving the
existing artifact identities and action leases.

`RELEASES_BUILD_CONNECTIONS=true` enables resolution of project build connections
through the configured Studio source broker. `GET .../execution` returns the
private connection to an authorized controller with `Cache-Control: no-store`.
Build and action claims require its `binding` in `x-release-execution`. Keep this
endpoint and its credentials inside the existing private Releases boundary.
The feature must be enabled on application and dependency-preparation services
before exposing project selection in Studio. Old installations omit the flag
and preserve their configured local execution behavior.

`RELEASES_THREAD_HOLDS=true` turns on the thread hold relay through the same
broker, which must route the `holds` action to the owning Studio. Without it,
`GET .../holds` answers 404 and controllers keep their earlier behaviour.
