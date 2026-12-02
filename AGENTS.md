# oss-releases

Read and apply the [shared contributor guide](.agents/oss-delivery/AGENTS.md),
copied here from the team's private oss-delivery repository at the revision in
[lock.json](.agents/oss-delivery/lock.json).
The complete pack is available locally in `.agents/skills/`; `.claude/skills/`
contains regular-file entrypoints to the same instructions.

Always apply [verified-delivery](.agents/skills/verified-delivery/SKILL.md) and
[workspace-cleanup](.agents/skills/workspace-cleanup/SKILL.md). Solve the requested
problem, use proportionate proof, run relevant existing staging smoke/evals,
and ship once the outcome and actual repository gates pass. Reuse valid evidence.
Temporary repro tests may be removed when they add no continuing value. Do not
add coverage quotas, mandatory test-first work, independent review, full-suite
reruns, or another approval round by default. Carry existing user authorization
through delivery; ask only for a genuinely missing decision or permission.

These notes and nested contributor files add repository facts and affected
commands, not extra process gates. Product authorization and data boundaries
remain part of correct behavior. Runtime-agent instructions describe agents
running inside the product and do not override this contributor workflow.
Maintainers update shared guidance in oss-delivery, then sync the pinned copy; do not fork
its managed files locally.

## Repository scope

Releases owns preview and promotion of validated source and artifact identities.
Keep the Horde validation checkpoint, Adam acceptance, preview identity, expected
main head, and deployed digest consistent. Do not replace its promotion protocol
with a GitHub-triggered bypass or replay an uncertain promotion as a new operation.

Keep signing keys, API credentials, project configuration secrets, and SQLite
runtime state out of Git. Deployment destinations come from trusted operator
configuration, not arbitrary client requests. Google Cloud access uses CLI tools
with an explicit project; the operator performs expired authentication.

## Relevant checks and delivery

Run `cargo fmt --all --check`, `cargo clippy --locked --all-targets -- -D warnings`,
and the affected `cargo test --locked` targets. [README.md](README.md) is the public
overview and local setup; [docs/reference.md](docs/reference.md) documents the
service contract and supported deployment paths. A process
health check alone does not verify promotion. Smoke-test the affected path when
behavior changes; guidance-only changes do not require an application release.

Use the configured canonical Foundry repository and Source review workflow for
contributor changes. Outside contributors follow CONTRIBUTING.md instead.
GitHub Actions is not the verification or delivery authority.
Keep GitHub support for customer source repositories; contributor review does not
change that provider contract. Respect the user's endpoint: a review branch or
Source submission does not authorize approval, merging, publication, or deployment.
