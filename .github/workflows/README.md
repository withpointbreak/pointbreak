# Workflow strategy

Workflows are split so pull requests get fast, complete signal on every change, while broader or
slower verification runs on a schedule. The full decision table for which local gate applies to a
change lives in `docs/development.md`; this note only records where each workflow sits and where a
new check belongs.

## Per-push (`ci.yml`)

Runs on every pull request and every push to `main`: lint, type checks, the default test suite,
the qualification smoke, and the per-surface checks (installer, skills, web, extension,
workflows, dependency audit). Jobs guarded by a condition render as `skipped` rows rather than disappearing, so a
reviewer can always see what did not run and why — the heavy jobs skip a `push` run only when the
`guard` job resolved the identical SHA as already green from its pull-request run.

## Scheduled (`nightly.yml`)

Runs once a day, and every job in it also carries `workflow_dispatch` so it can be triggered by
hand (`gh workflow run nightly.yml`) — a scheduled lane nobody can rerun on demand is a lane
nobody can debug. Hosts the full feature-on suite (`just test-full`), which no per-push lane
executes, the report-only subprocess-vs-gix parity harness (`just git-parity`), and the
cargo-deny advisory check — advisory failures are time-triggered (a new RUSTSEC entry, no code
change), so they belong here while the deterministic license/ban/source checks run per-push. Pushing a
branch whose name contains `full-ci` also runs the workflow, so the full suite can be exercised
on a risky change before it merges.

## Event-driven and scheduled (`project-sync.yml`)

A convenience mirror of the planning labels (`priority:*`, `effort:*`, `status:*`, `research`,
`tracking`) into the org project board's Priority, Effort, and Workflow fields; the labels on the
issue stay authoritative, and a missed or failed run leaves only the board stale. An `issues` event
syncs that issue; the daily run and `workflow_dispatch` reconcile every open issue, so a missed
webhook heals within a day. On a label event the guard re-reads the current labels and label
history, skips an event the label set has already moved past, reverts planning labels changed by
people without write access, keeps the `priority:*`/`effort:*` label added last (bot events
included), and comments when a removal leaves a namespace empty. Conflicting or missing
`priority:*`/`effort:*` labels are never resolved by picking one: the field is cleared, the item
leaves Ready, and the run warns. The decisions live in `scripts/project-sync-labels.sh` (fetched
at the triggering commit, since the workflow uses no checkout) and are tested by
`scripts/project-sync-labels-selftest.sh` under `just workflow-lint-assertions`. Needs the
`PROJECT_SYNC_TOKEN` repository secret (a fine-grained token with the organization permission
Projects: read and write and repository Issues: read); without it the sync step fails loudly and
the guard still runs. Theme on the board is hand-set and never touched. The label vocabulary
itself is documented in `CONTRIBUTING.md`.

## Runner-capacity retries (`retry-unacquired-jobs.yml`)

GitHub cancels a hosted job after 15 minutes when no runner picks it up, and the run reports
failure although none of our code ran. When every unsuccessful job in a `CI` or `Nightly` run ended
that way, this workflow reruns those jobs: once when the run finishes, then on a half-hourly
schedule, up to 8 attempts within 24 hours of the run being created. It leaves a run alone if any
other job failed or a newer run exists for the same ref, so it never retries a test failure. A
manual dispatch only reports its decisions unless `dry_run` is cleared. The decisions live in
`scripts/ci/retry-unacquired-runner-jobs.sh` and are tested by its selftest under
`just workflow-lint-assertions`. Remove the workflow once GitHub's macOS capacity recovers.

## Dispatch-only measurement (`windows-ci-measure.yml`)

Never runs on push, pull request, or a schedule. Each boolean input dispatches one Windows instrument,
one at a time: the suite's sys:user split, git spawn latency, Defender headroom, log-output cost, the
three-shard cache probe, and the TEMP volume probe (#822). The `journal-unavailable` job (#825) runs
alone. It deletes any USN journal on the runner's disposable `D:` and confirms that `fsutil` reports
error 1179 there. It then runs the ignored Windows-only library test that exercises the typed
`journal_unavailable` path against a store on `D:`, and the CLI's `store derived status` and
`store derived build` against a repository there. It uploads a receipt showing the typed reason and
zero background-worker retries. Dispatch it with
`gh workflow run windows-ci-measure.yml -f sys_user=false -f journal_unavailable=true`. Only this
disposable runner ever creates or deletes a journal; Pointbreak never does.

## Release (`release-plan.yml`, `release.yml`, `release-binaries.yml`, `verify-release.yml`)

Triggered by the release process, not by pushes; see `docs/releasing.md`.

## Where a new check belongs

- **Per-push** if it guards the correctness of every change.
- **Per-push behind a change-set condition** if it guards one surface; fail open — when the
  change set cannot be computed, run the job.
- **Scheduled** if it is broad, slow, or report-only; give it `workflow_dispatch` and a
  `timeout-minutes` bound like every other job.
- **Event-driven** if it reacts to repository metadata (issues, labels) rather than to code; keep
  it metadata-only, give it a daily reconcile so a missed event heals, and use only the tools on
  the runner image.

Text guards in `tests/github_actions.rs` pin this topology (job tiers, timeouts, the nextest
version, trigger shapes). Changing where or when a job runs means updating those guards in the
same change — that is deliberate.
