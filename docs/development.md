# Development and validation guide

Pointbreak uses `just` as the maintainer entrypoint for development, verification, packaging, and
product-evidence commands. Run `just` or `just --list` to see recipes, and use
`just --list --group <name>` to focus on one surface.

The `Justfile` owns executable composition. This guide owns the decision about which gate applies to
a change and how to interpret its result. Script-level ownership and side effects live in
`scripts/README.md`.

## Start with the changed surface

### Experimental enrolled-progress commands

The six private `__owned-*-v1` argv entries require
`--features experimental-enrolled-progress`. The feature is off by default,
including ordinary release builds. Default binaries reject these names as
unrecognized subcommands before reading their private requests. `--all-features`
does opt in; do not distribute such a binary as a default release.

The internal `__inspect-data-v1` transport remains available for ordinary
Inspector in every build. With the feature off, it rejects any enrolled
`selection` in its bootstrap before native ownership or repository access.

This is an experimental-entry gate, not native qualification or public repository
routing. Enrollment is irreversible through the public CLI and makes ordinary
clients refuse the enrolled store. Use only explicitly assigned disposable roots
after the applicable native readiness checks; never use an owner store.
The corresponding `owned_*_entry` integration suites require this feature too.
It does not change the platform restrictions on individual entries.

The pinned SQLite provider and its macOS/Windows private ABI remain
in the default dependency closure; disabling the command feature does not restore
unmodified upstream SQLite. Rust and C compiler caches are supported as trusted
build tools. For kache, use Cargo's `rustc-wrapper = "kache"` with `HOST_CC="kache cc"`,
`HOST_CXX="kache c++"` and `CC_KNOWN_WRAPPER_CUSTOM="kache"`. The native guard validates
cc's resolved command, including arguments that cc stores separately for wrappers;
it does not certify executable identity from a basename. Extra compiler arguments,
external C/preprocessor flags and `SQLITE_*` environment overrides (including
`SQLITE_HISTORY`) remain rejected when the build script runs. Feature, bundled-source, target, required-macro
and C ABI checks are unchanged. `just sqlite-build-admission-test` exercises the
actual build-script boundary with kache and rejected inputs, using this worktree's
own target directory and retaining its logs.
Pointbreak and its rusqlite wrapper resolve the same `pointbreak-libsqlite3-sys`
package from crates.io. Cargo fetches the patched source as part of a normal
locked build. Verify the release archive with `cargo package -p pointbreak --locked`.
See the [provider patch notes](https://github.com/withpointbreak/rusqlite/blob/47065d8515209a4afa96f0bc9210d51a7d79d7ae/libsqlite3-sys/PATCH-NOTES.md)
for the native changes and qualification obligations.

| Change surface | Minimum local gate | Add when applicable | Expected outcome |
| --- | --- | --- | --- |
| Rust library, CLI, or headless behavior | `just check` | Focused `just test-file <name>` or `just test -E '<filter>'` while iterating; `just test-full` when the change touches `src/bench_support/**`, `src/session/benchmark.rs`, `benches/store_foundation.rs`, or any `#[cfg(feature = "longitudinal-counting")]` counting site | Commit range, build, format, Clippy, and nextest suite pass |
| Platform-conditional Rust code | `just check` | `just check-types` on relevant non-Linux hosts/CI | All workspace targets and feature-gated arms type-check |
| Longitudinal evidence façade or contract | Focused longitudinal nextest filters, `just test-full`, `just longitudinal-contract`, and `just longitudinal-smoke` | Verify each completed native package with `just longitudinal-verify-package <root>`; native collection remains an explicit operator ledger | Contract hashes remain stable; receipt state/projection digests are derived from the in-memory fold of the listed events (no stored projection is read); disposable non-timing construction/pair/preflight/package mechanics pass; package verification is read-only and recursively hash-complete |
| Derived-access product core or bundled SQLite closure | Focused service and SQLite cursor/locator/semantic tests, default and `--no-default-features` builds, `just check`, `just test-full`, and `just derived-access-tests` | `just store-foundation-qualification-smoke` when changing default routing, derived-store filesystem scope, or qualification integration; run `just derived-change-read <request>` on both native package hosts when changing Profile/Changes/Attention or `/api/v2/history` routing or its evidence contract, binding separate clean harness/product identities, a distinct explicit `POINTBREAK_QUALIFICATION_HOST_IDENTITY` per host lane, the exact control-test binary, and Change plus Timeline storage probes; `just package-archive-selftest`; native Windows focused open/close test when changing SQLite ownership or linkage | One product SQLite implementation serves qualification; strict and active Change and Timeline documents remain wire-equivalent under exact public fixture authority; Legacy receipt V2 with evaluator v4/v5, and receipt V3 with evaluator v6, embed the frozen V1/v3 Change matrix and add Timeline typed-error, request-bounded service-child counter, lifecycle/concurrent-trust, invalid-signature recovery, and bodyless-storage witnesses; bundled SQLite remains in the normal package closure; explicit host-lane authority is stable across network changes; explicit `off` records zero physical actions and creates no derived path |
| Developer-only LMDB proof surface | Focused closure/core/lifecycle tests plus `cargo bench --locked --features bench,lmdb-proof --bench store_foundation -- --lmdb-proof-open-close`, `--lmdb-smoke`, and `--lmdb-lifecycle-smoke` | Compile every `.github/binary-targets.json` target; run plain open/close and native dependency inspection on representative macOS, Linux glibc, Linux musl, and Windows hosts; run the lifecycle smoke natively on Windows for open-handle replacement, interrupted-copy cleanup, and reopen evidence | Exact reviewed sources compile and link statically; semantic and lifecycle smoke are non-timing, public-input-only, and disposable; online copy/restore/repair receipts and native allocation inventory are exact; no encryption, production routing, performance evaluation, or default-package/release inclusion |
| Inspector `web/src` | `just check`, `just web-check`, `just web-verify` | `just web-test` while iterating; `just web-build` when intentionally refreshing the bundle | Rust gate passes, front-end lint/types/tests pass, and committed `assets/app.js` matches source |
| VS Code extension | `just check`, `just extension-check` | `just extension-package` when packaging, binary selection, or extension delivery changes | Rust and extension checks pass; optional host VSIX contains the intended binary |
| GitHub Actions, binary targets, packaging, or release identity | `just workflow-lint`, `just package-archive-selftest` | `just release-bump-selftest` for Cocogitto/tag changes; `just installer-selftest` for acquisition changes. CI's lint-workflows job runs actionlint via reviewdog plus `just workflow-lint-assertions`; the local umbrella covers both halves. The workflow tier strategy lives in `.github/workflows/README.md` | Workflow syntax and shell contracts pass without publication |
| Unix or Windows installer | `just installer-selftest` on the current host | Opposite-platform CI/live evidence required by `docs/releasing.md` | Hermetic acquisition, identity, upgrade, and rollback cases pass |
| Canonical Review example | `just review-example-verify` | Materialize into an empty repository when changing export/import behavior | Manifest, documents, projection identity, and source test agree |
| Review decision continuity | `just review-decision-browser-verify <empty-root>` | Inject the exact binary with `POINTBREAK_BINARY` for release evidence | Disposable canonical/synthetic stores pass browser behavior and viewport checks |
| Change-first Inspector product cut | `just change-inspector-browser-selftest`, then `POINTBREAK_BINARY=<absolute-exact-binary> just change-inspector-browser-verify <empty-root>` | Run `just change-inspector-browser-contract-selftest` directly while changing renderer, terminal parser, readiness, or transport-observer helpers; run the real gate after the exact source checkpoint and preserve its completion-last manifest, aggregate report, logs, recoverable missing-resource copy, and screenshots for human review | Offline harness contracts fail closed before browser allocation; a disposable public L2 matrix proves 363+ Changes with at most 100 live cards, exact final topology and wide/narrow shared-membership fixtures, distinct removed and recoverably missing exact resources with no substituted diff, resource filters, wide/narrow, light/dark, compact/comfortable, keyboard and modal focus behavior, reading return path, URL-preserving clear reset, unchanged-generation DOM retention, and reduced motion without opening an owner store; recoverable product failures are reported together without publishing a passing manifest |
| Product screenshots or marketing capture | Appropriate capture recipe plus asset tests | Marketing synchronization/check workflow and real visual review | Captures, manifest, canonical example, and visible product state agree |
| Timeline compatibility fixtures (`tests/support/assets/inspector-timeline-compat-v1/`) | `just test-full` | Commit any regenerated content-addressed events | The generator and its exclusion-matrix verifier run only under the `bench` feature; checked-in bytes must match the current generator |
| Agent Skills | `just skills-validate` | `just skills-link` for a local installation check | Each skill validates against the pinned validator and links remain controlled |

These are minimum gates, not substitutes for a task-specific acceptance matrix. A change that crosses
surfaces inherits every affected row.

For exact-source Change-read evidence, build the library and CLI control executables from the same clean
commit as the qualification harness with these frozen commands:

```bash
cargo +stable test --locked --features longitudinal-counting --lib --no-run
cargo +stable test --locked --features longitudinal-counting --bin pointbreak --no-run
```

The request binds each executable's bytes and canonical build command. Before accepting any lifecycle or
call-graph row, the runner executes a source-attestation test inside each binary and requires libtest output
proving that exactly one frozen, fully qualified test ran and passed. An exit code of zero with no matching
test is not evidence.

### Interaction-performance diagnostics

The interaction-performance receipt is an opt-in implementation and evidence diagnostic, not ordinary
telemetry or a product SLO. It is compiled only with `longitudinal-counting` and requires an explicit hidden
CLI request (or the corresponding explicit Inspector header). Ordinary/default and release-package builds do
not activate it.

Before review, changes to this surface run the focused interaction library/CLI filters and
`cli_interaction_performance`, default plus `--no-default-features` type/build checks, `just check`,
`just test-full`, `just longitudinal-contract`, and `just longitudinal-smoke`. The disposable correctness
matrix covers seven route IDs and three Attention setup/state cells, but contains no timing assertion and is
not representative-scale performance evidence. Active-unavailable Attention expects exactly one complete
`BackgroundMaintenance` child because that is existing product behavior; every other cell expects zero, and
all missing, extra, wrong-actor, duplicate, or incomplete child facts remain invalid.

Implementation Green does not establish final-path readiness. Final debug/release binary identity, preserved
L100 manifest access or cloning, exact-source compatibility, and a representative final-path case require a
separate readiness authorization. Baseline and evidence execution require another explicit authorization;
never run Pointbreak against the preserved seed or an owner store.

Current-product writer admission is intentionally bounded. Production `EventStore::record_event_once` and its
batch form point-read the immutable L2 activation and completion carriers; neither enumerates nor replays the
Journal. Callers that append a logical batch should retain one admitted writer session and authority lock while
supplying validated event slices incrementally, so neither the writer nor the deterministic longitudinal
generator needs to buffer the complete batch. Complete Journal scans remain required at reader, audit,
recovery, capability-reporting, and final projection boundaries. The capacity generator additionally supports
exact-subset same-root resume in bounded superblocks and repeats that exhaustive proof inside each stage's
authority lock before its first mutation.

Timeline evidence has explicit coexisting versions: legacy receipt V2 selects evaluator v4/v5; request/receipt
V3 selects evaluator v6 and typed Timeline row V2 with the counted pre-hydration safety boundary. Both embed
the complete V1 Change receipt. Legacy V1 barriers still require zero total pre-pin opens; V2 barriers require
completed fixed-owner safety probes, zero other opens and a separately counted same-child setup receipt.
No legacy raw receipt or summary is promoted into the new contract. The six Timeline suites use the Inspector
service child for both semantics and request-local counters; direct library counters remain V1 Change
characterization and are not substituted for `/api/v2/history` process evidence. A typed-failure fixture may
mark only its unavailable continuation-token storage sentinel absent. Do not invent a replacement token or
compare request-signed token hashes between hosts.

Bodyless-storage evidence derives its summary, prose, and raw-payload probe hashes from the public fixture
witness, binds the fixture-private path to the disposable repository, and derives the selected-store path
probe internally. The SQLite table, column, and index catalog must also remain free of body/search names.
Checkpoint/catalog reads occur in one read transaction and are retained only when before/during/after
carrier inventories and the selected publication remain unchanged. Pre-cut receipts are diagnostic-only and
must name the complete non-empty set of failed matrix rows; they can never enter a qualification package.

Any new external longitudinal driver that captures process CPU on macOS must use
`capture_longitudinal_process_snapshot_v1`. The helper applies the live Mach timebase before returning
nanoseconds and retains that timebase in the snapshot. It fails closed on other platforms rather than
reporting unavailable CPU as zero. Historical receipts that did not normalize at capture remain immutable
and require a separately bound additive correction; do not rewrite them in place.

## What `just check` covers

`just check` runs, in order:

1. `commit-check` for the configured commit range;
2. a debug Rust build;
3. Rust formatting and Clippy across the workspace, all targets, and all features; and
4. the default Rust nextest suite (the qualification-evidence harness compiles and is
   clippy-linted in step 3 under `--all-features`, but its tests run only under `just test-full`).

It deliberately does **not** install or run Node, build the Inspector bundle, check the VS Code
extension, lint workflows, exercise installers, or run real-browser evidence. Those surfaces have
separate prerequisites and failure meanings, so the repository does not provide a misleading
`check-all` recipe.

### What `just test` does not run

The qualification-evidence harness is gated behind the `bench` feature at five module
declarations across three files: `derived_access` and `foundation` in `src/bench_support.rs`,
`builder` and `evidence` in `src/bench_support/longitudinal/mod.rs`, and `benchmark` in
`src/session/mod.rs`. A featureless run therefore compiles and executes neither those roughly
79k lines nor the roughly 348 tests inside them, which is what keeps the default wall clock
usable. The deterministic longitudinal contracts, the counting sites, and the control-registry
tests all stay in the default lane.

Run `just test-full` to run the default suite plus the harness. Do that before landing a change
to the harness itself, to `src/session/benchmark.rs`, to `benches/store_foundation.rs`, or to any
counting site — and whenever a generated fixture the harness owns may need refreshing. It selects
`longitudinal-counting` (which implies `bench`), deliberately not `--all-features`: the
`gix-parity` and `lmdb-proof` lanes stay separate and keep their own recipes.

In CI, the scheduled `test-full (ubuntu-latest)` lane in `.github/workflows/nightly.yml` runs the
same command once a day, so the feature-gated tests that no per-push lane executes still run on a
cadence. Trigger it by hand with `workflow_dispatch` (`gh workflow run nightly.yml`) before landing
a risky change to that surface rather than waiting for the schedule — or push a branch whose name
contains `full-ci` (for example `feat/event-walk-full-ci`): the scheduled workflow also fires on
such branches, so the full suite runs on the exact pre-merge commits without leaving the terminal.

During an uncommitted first edit, `commit-check` may have no task commit to inspect. Run focused tests
while iterating, then run `just check` after creating the reviewable commit range or pass the intended
range to `just commit-check` explicitly.

The differential git-backend parity harness is a separate gate. Git access runs through a typed
backend seam (ADR-0040): the in-process `gix` backend ships in the default build (the `gix`
feature, on by default) and the qualified read/scalar classes route to it, while the capture diff
and write-tree stay on subprocess `git` permanently. `POINTBREAK_GIT_BACKEND=subprocess` is the
runtime escape hatch, and `--no-default-features` builds the subprocess-only backend. `just check`
covers the `gix` code (Clippy runs `--all-features`) but does not run the parity harness, which is
gated on `--features gix-parity` and exercised by `just git-parity` — and by the scheduled lane in
`.github/workflows/nightly.yml` on macOS and Windows, dispatchable by hand. Run `just
git-parity` when you change the git seam or either backend; `just git-bench` prints the per-operation
subprocess-vs-gix win. See `docs/adr/adr-0040-git-backend-seam-and-hybrid.md`.

### Integration tests and the caller's identity

The shared integration harness in `tests/support` spawns every `pointbreak` binary under a
per-test scratch `POINTBREAK_HOME` with `POINTBREAK_ACTOR_ID`, `POINTBREAK_SIGNING`, and
`POINTBREAK_SIGNING_KEY` cleared, alongside the log, format, color, and theme selectors it already
removed. The scratch home is one directory per test thread, created on the first spawn and removed
when the test ends, so fixture preparation, the write under test, and every later command in that
test share it. A test's writes therefore derive their actor from the fixture repository's git identity
and never mint, reuse, or sign with a key in the caller's real home, so the gates and focused test
runs are safe from a shell or agent session that has an identity exported. A test that needs an
identity, or a home it can inspect, names it through `pointbreak_env`; `tests/harness_isolation.rs`
pins this contract.

## Generated and protected artifacts

Some commands are intentionally mutating:

| Command | Writes | Rule |
| --- | --- | --- |
| `just fix` | Rust source formatting and Clippy fixes | Inspect every edit; it allows dirty/staged input |
| `just reader-profile-generate` | `src/documents/change_reader_profile_v1.json` | Run after intentionally changing the Rust Change reader registry; both bundled clients consume this checked-in derivative |
| `just web-build` | Committed Inspector `assets/app.js` | Run only after editing web source; finish with `just web-verify` |
| `just extension-package` | Local VSIX/package output | Treat as disposable dogfood output unless a task explicitly preserves it |
| `just longitudinal-smoke` | Disposable public roots under the host temporary directory | Non-timing only; output is never terminal or native qualification evidence |
| `just derived-change-read-diagnostic <request>` | One empty external workspace containing isolated public fixture clones | Emits only schema-less diagnostic case statuses for the wrapper; it is never a receipt, fragment, package, or terminal evidence input. |
| `just review-example-export …` | Canonical example output | Export from an explicit source repository, inspect the pack, then verify it |
| `just change-inspector-browser-verify <empty-root>` | A disposable public-L2 fixture repository, home, retained recovery copy for the intentionally missing artifact, logs, screenshots, and completion-last manifest beneath the caller-supplied root | The root must start empty and stay outside the worktree; require a clean worktree and exact injected binary. The manifest is evidence only when it exists last, names the same clean source commit and binary, matches the browser report, and binds every retained browser output by SHA-256. |
| Screenshot capture recipes | PNG files and optional provenance manifest | Capture committed UI from the intended record; visually inspect both themes |
| `just migrate-store-common-dir …` | Pointbreak store placement | Non-destructive and idempotent, but still durable state; inspect the target repo first |

Freshness commands such as `just web-verify`, `just review-example-verify`, and marketing lock checks
are not regeneration instructions. If one fails, establish whether the derivative is stale or the
claimed source identity is wrong before writing anything.

## Release and publication boundary

The release self-tests are nonpublishing mechanics checks. They do not authorize or perform a public
release. Current commands, credentials, exact-parent requirements, and the explicit owner gate live
in `docs/releasing.md`.

In particular:

- `just package-archive-selftest` validates Cargo/package/archive mechanics locally;
- `just release-bump-selftest` validates Cocogitto and signed-tag mechanics in temporary repos;
- `just installer-selftest` validates the current host installer against local fixtures; and
- `just workflow-lint` validates workflow and shell contracts.

Public truth is established only by the owner-authorized release workflow followed by published-
release verification and any required installed-product or browser evidence.

## Interpreting failures

| Class | Typical signal | First response |
| --- | --- | --- |
| Prerequisite/environment | Command or tool missing, dependency not installed, browser unavailable, credentials rejected | Repair the environment and rerun; do not weaken the check |
| Stale generated artifact | `git diff --exit-code` reports a generated file changed | Regenerate through the owning command and inspect why the bytes changed |
| Identity/provenance mismatch | Commit, tag, digest, manifest, archive, installer, or binary fields disagree | Stop and reconcile the exact source; never edit the identity field in isolation |
| Contract drift | Schema/layout/target/transaction assertion fails | Decide whether implementation or reviewed contract is wrong, then change the owner |
| Behavior regression | Valid fixture reaches the product but semantic/browser assertion fails | Preserve evidence and debug the affected behavior |

Do not turn a fail-closed identity or protected-proof check into a write path merely to make it green.

Do not build or install into a target directory while a gate is running in it: concurrently building or
installing into a target used by a running suite can replace the executable the suite spawns. The signals
are `run pointbreak binary: ... NotFound` and, under `just test-full`, a binary built without the
feature that rejects `--longitudinal-counting`. Rerun once nothing else is building in that target
directory.

## Prerequisites and setup

- Provision the toolchain with `nix develop`, `mise install`, or a manual `rustup` setup; see
  `CONTRIBUTING.md` for the three environment options.
- Run `just setup-hooks` once per clone for Cocogitto commit and branch checks (the Nix shell and
  mise do this for you).
- Run `just web-install` before Inspector Node commands and `just extension-install` before VS Code
  extension commands.
- `just workflow-lint` requires `actionlint`, `shellcheck`, and `jq`.
- Browser evidence requires the repository's supported browser tooling and an empty disposable root.
- Commands that accept `POINTBREAK_BINARY` require an absolute executable path. Release evidence
  should inject the exact installed or exact-tag binary instead of rebuilding implicitly.

See `scripts/README.md` for script inventory, mutation boundaries, and script-specific failure
classes.

### Private append-progress native gate

Changes under `src/session/append_progress/` also require
`just test-append-progress-native <reviewed-config.json>` on macOS/APFS and Windows/NTFS.
The gate enumerates all applicable cases in `scripts/append-progress-cases.json`, checks
compiled names and ignore flags, and requires an exact passing JUnit result for every case.
It runs 53 cases on macOS (including the five S20 predecessor scenarios) and 52 on Windows.
The auxiliary child entry is invoked only by its parent, with exact assignment/name/mode evidence.
Windows native cases require the normal nonadmin owner console and the checked external ACL helper.
The three pure cases remain ordinary tests; macOS additionally retains 49 ordinary native cases.

This gate consumes already-built binaries and fresh, explicitly assigned fixtures; it never builds,
retries, adopts an existing root, or cleans up retained evidence. Prepare the reviewed configuration
and native parent before invoking it; see the script contract in `scripts/README.md`.
Missing setup is a failure. For these changes, `just check` alone is incomplete: require both native
host receipts plus the full macOS default gate. Windows native receipts do not imply a full Windows
default-suite pass, public enrollment qualification, or Inspector validation.

The operator-owned `owned_enrollment_binary_roundtrip` test in
`tests/owned_enrollment_entry.rs` is explicitly ignored. Running it requires review of the
exact source and caller, native readiness, and fresh absolute root and key directories
assigned and retained by the operator through `POINTBREAK_NATIVE_ENTRY_ROOT` and
`POINTBREAK_NATIVE_ENTRY_KEYS`. Its ordinary refusal control,
`private_bootstrap_refuses_before_key_or_root_access`, remains selected. Neither the default
suite nor `just test-full` runs the ignored roundtrip; passing either suite does not establish
native enrollment qualification.

### Private Change creation and capture

On macOS and Windows, the `__owned-change-v1 <enrollment-request-hex> <mode> change create ...`
entry selects a disposable whole-command owner before the real CLI parser and signing
handler. Use `enroll-empty` to enroll and `resume` to retry. Two diagnostic modes exit 79
after the SQLite owner finishes. `resume-cut-after-intent` stops after the next new durable
intent, before its event file is published. `resume-cut-after-presence` stops after proof
of publication, before settlement. Both use an explicitly assigned disposable clone-local
repository. Retry with the same request and operation ID. Once the ledger proves absence,
the same signed event gets a fresh physical attempt. A receipt or proof of presence retains
the publishing attempt ID.

After initial capture, explicitly rebuild the enrolled projection and request
`{"review_cursor":{"changeId":"…","revisionId":"…"}}` through `__owned-data-v1`.
Pass the returned `reviewCursor.token` to the private `change capture` handler with
`--cursor <token> --advance replace`, a fresh operation ID and the signing key.
This replaces one exact current Revision in the same Change with a newly proposed Revision.
A retry requires the original source, options, operation ID and signer. The frozen plan
binds its three signed events to the progress position at admission. An intervening
writer prevents an incomplete replacement from continuing. If membership was recorded before
the interruption, the successor and each predecessor with a missing supersession remain current.
Rebuild to inspect those Revisions and the relations that were recorded. A finished replacement can
be retried after later writes have settled. Rebuild explicitly to read the new current
Revision. Existing observations remain addressable on their original Revision.

On macOS and Windows, use the same exact current cursor with `--advance parallel` to add a new current
Revision to the Change. The signed plan contains a proposal and a membership assertion.
An interrupted retry must use the original intent and source. After explicit recovery,
Inspector offers each current Revision with its own captured artifact and review evidence.

On macOS and Windows, consolidate current Revisions with `--advance replace`. The cursor selects the
first predecessor. Name each additional predecessor with `--predecessor <revision-id>` and
its matching `--predecessor-artifact-hash <hash>`. The signed plan binds the exact predecessor
set and records one supersession per distinct predecessor in canonical order. Retry with
the same cursor, operation and captured content. After recovery, only the named predecessors
have been superseded. Their review evidence stays on the original exact Revisions.

On macOS and Windows, the same private entry in `resume` mode admits `observation add` with
a captured `--review-cursor`, `--track`, `--title` and explicit `--sign-key`.
This slice supports Revision-level observations with inline or absent bodies.
The first write verifies the cursor and reads the selected proposal by its exact key.
Retry with the original cursor, signing key and inputs. The retained signed event and
admission let an interrupted append settle even while ordinary reads are stale.
The completed duplicate reports the existing observation. Explicit recovery makes
the observation visible on its original Revision in Inspector. On NTFS the writer retains
the operations directory and flushes the signed plan, its directory and the enrolled store
before settlement. A competing handle that denies the required write access refuses retry.

The private stderr `private-change-ack:` diagnostic reports the actual authority outcome,
append settlement and derived availability. The public Change operation receipt is unchanged.
No derived token is emitted by this consumer; strict readers, legacy coordinators and
administrative routes refuse an enrolled or partially enrolled root.

`tests/owned_change_entry.rs` is ignored by ordinary test runs and requires an assigned,
empty retained parent in `POINTBREAK_CONSUMER_FIXTURE`, exact source/caller review and the
approved macOS diagnostic readiness. Its two profile cases exercise real parsing/signing,
original-plan retry, interruption/settlement, absent projection, off mode and strict refusal.
These controls do not replace default/full-suite, Windows, Inspector or final qualification.

The private `resume-step-events` mode uses the same whole-process owner and real
create or capture handler. After each record releases its complete event admission,
it emits `private-change-step:` on stderr and waits at most 30 seconds for one newline
on stdin. The actual batch remains alive; an error marks the command stopped before its
step. This explicit diagnostic never grants ownership to an embedding host.
`tests/support/c5_owned_batch.rs` specifies separately owned same-clone A1/B1/A2/A3
publication, original-plan retry, and gap refusal with error-path cleanup. Its interleaving
case requires `longitudinal-counting`; counter context labels are test fixtures, not
qualification execution identities. Run these ignored native controls only after exact
source/caller review and separately admitted dependency, target and capacity readiness.

### Experimental repository-backed capture on Windows

The private Windows Change entry supports initial capture, single-predecessor replacement, intentional parallel capture and multi-predecessor consolidation
on a disposable, clone-local Git repository on fixed local NTFS. Pass the worktree root as the repository. Provision
the empty store at the resolved Git common
directory's `pointbreak` child with the enrolled store's protected owner DACL. The
command uses the existing owned-process, authority-lock, enrollment and append path.
The experimental Inspector data process uses the existing clone lock to read the same
physical repository. On a newly captured store, an ordinary current read returns a
retryable projection error. The operator can use Inspector’s recovery action to build
and publish the projection. The Windows current-read test checks the captured Revision
and artifact through the rendered Current Revision control after reload. The focused replacement
test stops after B's first presence proof, retries the original plan, then opens both exact
Revision views. It checks that B is the sole current Revision and A retains its signed observation.
The parallel case opens both rendered current choices and checks that only A shows the original observation.
The consolidation case interrupts C between supersessions. Inspector must offer only C as current,
and A and B must each show the observation signed for that exact predecessor.

* Acquire the stable lock in the physical Git common directory. Retain the ancestry,
  common directory, lock, worktree and store handles. Validate volume and file IDs,
  object kinds and the absence of reparse points. Re-resolve repository controls under
  that admission before each signed event. Contention refuses before publication.
* Flush the exact signed plan and captured object through writable handles. Flush each
  parent directory back to the admitted store and the store entry's Git common
  directory. Recheck the names against the retained handle identities. A failed flush
  or a changed object stops publication and preserves the original retry inputs.
* The focused test interrupts after durable presence, starts a fresh process, and checks
  the same signed bytes and original attempt through completion and duplicate retry.
  The durability boundary is process termination with NTFS and the operating system
  still running. Run the test in the non-elevated repository owner's console.
