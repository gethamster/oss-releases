---
name: release-efficiency
description: >-
  Use when changing a build or release pipeline, diagnosing slow CI or publication,
  or reducing delivery time. Measure the actual bottleneck, improve scheduling and
  artifact reuse, and preserve required verification and approvals while fixing forward.
metadata:
  audience: "contributors"
---

# Release Efficiency

Improve the time needed to deliver verified work through the owning repository’s
existing pipeline. Follow [verified-delivery](../verified-delivery/SKILL.md) for
authorization, required checks, evidence reuse, and the requested completion
boundary. This skill adds pipeline diagnosis and optimization; it does not add a
release stage or require every coding task to tune CI.

## Find the actual bottleneck

Read the pipeline configuration, the version of the controller actually running,
and representative completed or failed runs. For tenant iteration, trace the path
from commit creation through acceptance on `main`, build, deployment readiness,
and the affected smoke passing on the intended tenant. Watch the smoke's
correlated traces and include queueing and shared-resource waits in the timing.
Use the exact deployed revision and tenant in the result. A checkout is not proof
that its release tooling is deployed.

Use [Timing and caches](references/timing-and-caches.md) to separate waiting from
execution, compare equivalent workloads, and check whether caching works in the
actual runner environment. Read the slow step’s log before changing it. Report
missing timings as unknown and use agreed repository targets rather than
inventing universal delivery deadlines.

## Shorten the path without weakening it

Keep the iteration on the requested tenant. Deploy the retained build directly
and run the affected smoke there. Broader track promotion, installation sweeps,
and fixed observation windows belong on the critical path only when they are
part of the user's requested destination. Keep enforced protections and actual
artifact compatibility requirements.

Remove demonstrated duplicate work before adding caches, services, workers, or
longer timeouts. Parallelize independent builds when the saved time exceeds contention and
coordination costs. Serialize real dependencies and
mutations of shared staging environments; keep one owner for those environments.

Delete obsolete checks, one-time repair paths, and superseded scripts directly.
Do not replace their overhead with a new classifier, registry, harness, mandatory
benchmark, or approval unless the requested result requires it. Missing timing
data does not justify retaining demonstrably unused work or delaying its removal.

Preserve mandatory tests, protections, human decisions, and security boundaries.
Reuse completed builds and still-valid evidence under the owning policy. A
cancelled or superseded deployment does not invalidate a successfully built
artifact, but changed inputs can invalidate the artifact’s qualification.

Ship ready work after any required review before expanding a historical investigation. Keep
unrelated failures scoped to their affected operations unless they block a
required dependency or gate. Do not classify an unfinished or skipped required
check as an optimization.

## Move the pipeline forward coherently

Use [Pipeline updates](references/pipeline-compatibility.md) when changing
manifests, dispatchers, artifact handling, or staging coordination. Update
the actual consumers and inputs to the current contract in dependency order.
Fix forward without rollback support, dual formats, or legacy readers.

## Keep release invariants whole

A rule between track components (for example: thread images that carry no agent
ship only beside an agent that delivers itself) holds only if every write to any
component it depends on checks it. Name the rule's inputs once in code and check
it on a write to any of them, never only for the component a change was written
for. Before shipping a guard or pin change, trace every consumer of the
affected values: Standalone point assembly, developer-preview pins, promotion,
pre-release checks and hosted readers of the track. Then decide what each does
when the rule fails. A guard that holds every unrelated component until one
build lands is a pipeline stall; let changes that cannot affect the rule proceed
on inputs that still satisfy it.

## Shepherd a rollout on evidence

Report a stage as done only after reading the log line or state that shows it,
and label everything else as expected. Watch a rollout for failure: a watcher
must alert on the first retry, hold or traceback on the critical path, or on no
progress within a bounded time, not only on the success line. A queued build, an
accepted push or a published artifact is not a release that reached its
installations.

## Verify the improvement

Use existing run records and one relevant post-change observation to check the
affected pipeline path. Run applicable existing checks once; repeat only for a
material change or observed failure. Compare available timings under similar
workloads and runner conditions, including work moved into another stage. Do not
create a recurring measurement or verification process for a bounded cleanup.

Report the bottleneck, change, commit-to-working-tenant time, stage times,
workload conditions, and remaining uncertainty. Keep commit acceptance, build
completion, publication, deployment readiness, and passing smoke timestamps
explicit so a faster queue cannot be reported as a faster tenant rollout.
Retain verification of the artifact or operation at the requested endpoint. An accepted pipeline edit or queued build does not prove
a speed improvement.
