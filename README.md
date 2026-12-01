# Releases

[![Licence: Apache-2.0 with Commons Clause](https://img.shields.io/badge/licence-Apache--2.0%20%2B%20Commons%20Clause-blue)](LICENSE)

**Releases takes a change your checks already passed, gives you a preview to
try, and ships exactly what you tried.**

It is the build and release service of [Hamster OSS][hamster]. When a thread's
work is ready, the validation step signs a checkpoint that names the exact
commit, tree and built image. Releases runs that image as a preview. Once a
person accepts the preview, Releases merges the branch into `main` (the merged
tree is exactly the one that was checked) and deploys the same image. It never
rebuilds between the preview and production, and it never moves `main` if
someone else moved it first.

You do not need GitHub Actions or a pull request for any of this. GitHub still
works: Releases can mirror a GitHub repository in and publish each release back
out.

## What it does

- **Previews.** Each piece of work gets a stable preview address, running the
  image that was built and checked.
- **Promotion.** An accepted preview is merged into `main` with a
  compare-and-swap on the expected head, then deployed by image digest. A lost
  response is reconciled, never replayed as a new release.
- **Managed builds.** A project can keep its build recipe in its own source
  (Dagger, or a native worker on Linux or macOS). Releases freezes the source,
  runs the recipe, keeps the artifacts by SHA-256 and passes secrets only to the
  build that is allowed them.
- **Deploy targets.** Docker Compose on a private daemon, a local Docker host, a
  verified native process, or Google Cloud Run.
- **A record of every release**, as events you can page through and observations
  you can send to your telemetry.

## How it works

```mermaid
flowchart LR
  V[Validated checkpoint<br/>commit, tree, image] --> P[Releases preview]
  P --> A[A person accepts the preview]
  A --> M[Merge into main<br/>only if main has not moved]
  M --> D[Deploy the same image]
  D --> R[Release record and events]
```

Releases is one Rust program with one SQLite database and an operator-owned
project file. Clients name a project; where it deploys, which images it may use
and which identities it runs as all come from that file, so no request can point
a release somewhere else. Checkpoints and acceptances are signed with two
separate keys that Releases only verifies; it cannot sign anything itself.

A note on names: a **Run** is one piece of delivery work, and **Horde** is the
older name of the step that validates it and signs the checkpoint. Both names
stay in key names, signature domains and image labels, because changing them
would break checkpoints that are already signed.

## Run it locally

You need Rust 1.98 or newer and Git. Docker Compose targets also need the Docker
CLI with its Compose plugin; Cloud Run targets need the Google Cloud CLI.

```sh
git clone https://github.com/gethamster/oss-releases.git
cd oss-releases
cp config.example.json /tmp/releases-config.json   # then edit the project in it

export RELEASES_CONFIG=/tmp/releases-config.json
export RELEASES_DB=/tmp/releases.db
export RELEASES_API_TOKEN="$(openssl rand -hex 32)"
export RELEASES_HORDE_ATTESTATION_KEY="$(openssl rand -base64 32)"
export RELEASES_ADAM_ACCEPTANCE_KEY="$(openssl rand -base64 32)"
cargo run --locked --bin releases -- serve
```

Releases listens on `127.0.0.1:8082`, and `curl http://127.0.0.1:8082/healthz`
answers 200. In real use the two keys are shared with the services that sign
checkpoints and acceptances. To start it before any project is set up, run
`SYSTEM_SETUP_ONLY=1 cargo run --locked --bin releases -- serve` instead: it answers health
checks and refuses everything else.

## Explore further

- [Reference](docs/reference.md): every API, the managed build and publication
  paths, configuration, telemetry and limits.
- [Previews](docs/preview.md): how a signed checkpoint becomes a preview.
- [Deployment profiles](docs/deployment-profiles.md): local Docker hosts and
  verified native processes.

## How it fits with the other Hamster repositories

| Repository | What it is |
| --- | --- |
| [Hamster OSS][hamster] | Studio, threads, Chief and the installer: where people and agents work together |
| Releases (this one) | Previews, promotion and managed builds for the work a thread delivers |
| [Adam][adam] | The Rust agent framework Chief and delivery sandboxes are built on; it signs acceptances |
| [OpenShell (Hamster fork)][openshell] | Policy-enforced sandboxes for agents |

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md). In short:

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

The tests use temporary Git repositories and mocked deploy targets, so they need
no cloud account. The team develops Releases in its own Git and mirrors it to
this GitHub repository; pull requests we accept here are synced back.

## Community and support

- **Bugs and feature requests:** [GitHub Issues][issues]. Please use the templates.
- **Security problems:** report them privately, as [SECURITY.md](SECURITY.md)
  explains. Do not open a public issue.
- Everyone taking part follows our [Code of Conduct](CODE_OF_CONDUCT.md).

## Licence

Hamster-authored work in this repository is **source-available** under the
[Apache License 2.0 with the Commons Clause License Condition v1.0](LICENSE).
The Commons Clause restricts selling the software, as the licence defines it.
This combination is not an OSI-approved open-source licence. Third-party
material keeps its own licence; see [NOTICE](NOTICE). Licences already granted
for earlier versions remain in effect.

- **Can I use it at work?** Yes. You can read, run, change and self-host it, for
  yourself or for your company, including in production.
- **Can I change it and share my changes?** Yes, under the same licence, and you
  can contribute them back here.
- **What can't I do?** Sell it. That includes selling hosting, support or
  consulting whose value comes entirely or mainly from this software, without a
  commercial licence from Hamster.
- **I want to offer it commercially.** Contact us at max@tryhamster.com.

<!-- Repository addresses. When a repository is renamed, change it here. -->
[hamster]: https://github.com/gethamster/hamster
[adam]: https://github.com/gethamster/adam
[openshell]: https://github.com/gethamster/oss-openshell
[issues]: https://github.com/gethamster/oss-releases/issues

CLA check test.