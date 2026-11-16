---
name: verified-delivery
description: >-
  Always apply to contributor changes. Solve the requested problem, run the
  relevant staging smoke checks and evals, decide pass or fail, and ship the fix.
  Always fast-forward on the current canonical architecture and fix forward.
  Avoid speculative engineering, unnecessary permanent tests, and repeated
  analysis or review after the evidence is sufficient.
metadata:
  always-run: "true"
  audience: "contributors"
---

# Verified Delivery

Always fast-forward. Work against the current canonical architecture and fix forward. Do
not plan for, implement, or maintain rollbacks, legacy adapters, dual protocols,
backports that preserve obsolete architectures, or speculative compatibility layers. Do
not create technical debt to accommodate old instances. Update affected consumers
coherently, remove superseded implementation paths within the authorized scope, and
verify the real current user flow.

Solve the problem and ship the fix. Overthinking, speculative redesign, duplicate
checks, and repeated reviews consume time and money without improving delivery.
Use judgment to finish the requested work, not to invent more work.

**Do not introduce delivery machinery without a current, concrete need.** Tests,
scripts, gates, holds, adapters, migration helpers, and documentation all carry
maintenance cost. Reuse what exists and remove superseded machinery with the
behavior it served. Do not replace removed tests with meta-tests, deletion
checks, a new framework, or an additional approval step.

For managed tenant releases, make the smallest complete increment pass relevant
local checks, commit to canonical `main` through the authorized operation, and
let Foundry build once. Deploy those retained artifacts to the requested tenant
or the configured contributor test tenant. Watch correlated traces while running the affected
smoke test, then fix and repeat from the observed result. Follow the user's
explicit workflow and the repository's enforced protections. Generic contributor
checklists do not add PR, review, coverage, or rollout stages.

For Hamster OSS repositories, push only to canonical Foundry through its Source
workflow. Do not push branches or tags to GitHub, open GitHub pull requests, or
synchronize GitHub mirrors unless the user explicitly requests that GitHub action.
An `origin` pointing at GitHub is not the delivery destination. Mirror lag does not
make a Foundry push incomplete or authorize a second push.

1. **Find the concrete problem.** Read enough source and evidence to understand
   the reported failure or requested behavior. Use an existing reproduction when
   available. Do not turn a bounded bug into a repository-wide investigation.
2. **Make the smallest complete fix.** Establish the current canonical source
   revision and architecture before changing an older checkout or instance.
   Preserve the requested behavior using that architecture and its delivery path.
   Do not add an architecture, framework, abstraction, or unrelated refactor to
   make a local repair elegant.
   For pull-and-iterate work, preserve upstream structure and replay only the
   required delta. Do not migrate providers, schemas, identifiers, or installation
   machinery unless the requested behavior or a demonstrated incompatibility
   requires it. Preserve data and authorization boundaries while updating
   affected consumers together; do not preserve superseded architectures.
3. **Prove the fix efficiently.** A test is a tool, not an automatic deliverable.
   Use a temporary reproduction or focused test when it helps, then remove it
   if it adds no continuing value. Keep a regression only when it protects a
   meaningful contract or likely recurrence at reasonable maintenance cost.
   Preserve useful existing tests and required repository checks.
   For removal-only work, inspect remaining callers and run the applicable
   existing check once. Do not recreate deleted assertions elsewhere or
   repeatedly reconsider an established removal decision without new evidence.
4. **Commit, build, and deploy.** For an enrolled managed release, commit the
   verified change to canonical `main` through the existing accepted-main
   operation. Follow the accepted revision's Foundry build and immediately deploy
   its retained artifacts to the intended tenant. Preserve the build cache and
   reuse successful artifacts for publication, deployment, and retries. Rebuild
   when the source or build inputs change. Keep unrelated release-track promotion
   outside this iteration unless the user requested that destination.
5. **Smoke-test with traces.** Confirm that the intended revision serves the
   tenant, run the affected real user journey, and watch its correlated traces
   and errors during the smoke. Use existing tenant identities, smoke checks,
   evals, and trace tools. A readiness response alone does not establish that the
   requested behavior works. Repair a demonstrated failure and rerun its affected
   check. Keep valid evidence for unchanged inputs.
6. **Decide and report.** Complete the iteration when the intended tenant serves
   the exact revision and the affected smoke passes without related trace errors.
   Record commit creation and acceptance on `main`, build start and finish,
   deployment readiness, and smoke completion. Report commit-to-working-tenant
   time with stage delays, the tenant and revision, and any remaining failure.
   Use the requested endpoint for package or guidance-only changes. Continue to a
   broader release destination when the user requested it.

For a System release-track request, use the current owning runbook and the user's
authorized destination. See [Release-track completion](references/verification.md#release-track-completion)
for evidence reuse and resource ownership; do not create extra stages or waits.

Use [Checks and eval decisions](references/verification.md) when choosing proof,
retaining a test, or deciding whether another check is warranted. If a normal
fix is genuinely blocked by an unresolved incident or uncertain committed effect,
use [incident-recovery](../incident-recovery/SKILL.md); do not load its full
investigation procedure for every bug.

Continue within existing authorization. A missing required staging environment,
failed mandatory gate, or missing permission is a specific blocker to report,
not permission to fake a pass or bypass a protection. Complete independent work
while it is resolved. Do not re-ask for authority already granted. Before declaring an action blocked,
identify the actual user instruction, repository rule, tool denial, or enforced
policy that requires it. A configured preference alone does not establish a
mandatory gate. Use a supported task-scoped option when permitted; changing
persistent/global configuration still needs applicable authority. Report the
source and impact accurately. After a denial, follow the host's retry rules;
never change execution routes to evade it.

Keep ownership of recoverable failures. Repair the cause, reconcile the original
operation when effects are uncertain, and continue without asking the user to
retry. A status such as "held" or "retry boundary" is not a completion result.
Ask for user action only when a concrete permission, credential, or decision is
missing; name that action and continue independent work.

Report the fix, the smoke/eval result, and the shipped revision or exact blocker.
Keep it short. Follow [workspace-cleanup](../workspace-cleanup/SKILL.md) for task
resources; cleanup is not a new engineering project.
