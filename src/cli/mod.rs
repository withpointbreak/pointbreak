use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

#[cfg(feature = "longitudinal-counting")]
use base64::Engine as _;
#[cfg(feature = "longitudinal-counting")]
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use clap::error::ErrorKind;
use clap::{Parser, Subcommand};
#[cfg(feature = "longitudinal-counting")]
use sha2::{Digest as _, Sha256};

use crate::cli_tracing::TracingArgs;

mod assessment;
mod association;
mod attention;
mod capture;
mod change;
pub(crate) mod common;
#[cfg(test)]
#[path = "../../tests/support/derived_exact_read_corruption.rs"]
mod derived_exact_read_corruption;
mod derived_read;
mod diff;
mod endorse;
mod fact;
mod history;
mod id_resolver;
mod identity;
mod input_request;
pub(crate) mod inspect;
mod json;
mod key;
pub(crate) mod legacy_admission;
mod observation;
mod output;
mod revision;
mod store;
mod summary;
mod theme;
mod validation;
mod version;

#[cfg(test)]
mod about_bleed_guard;
#[cfg(test)]
mod help_hygiene_guard;
#[cfg(test)]
mod help_vocab_guard;
#[cfg(test)]
mod reference_coverage;
#[cfg(test)]
mod workflow_help_guard;

/// The root `--help` narrative: the five-stage review model over the existing
/// flattened families, the short first-review path, and direct recovery
/// pointers. Narrative only — it adds no command, alias, flag, or default, and
/// `workflow_help_guard` pins both the rendered content and that boundary.
const ROOT_LONG_ABOUT: &str = "\
Durable, local-first review record for code changes that humans and coding \
agents build together.

A review moves through five stages: Work -> Claims -> Evidence -> Questions -> Call.

  Work — what changed: capture, change, revision, inspect
  Claims — what an author or reviewer asserts: observation
  Evidence — what was checked: validation
  Questions — what still needs judgment: input-request
  Call — the current assessment: assessment

Across the stages, attention lists the outstanding items that need judgment (change
attention lists the Changes still awaiting a call), and association records where
the reviewed work landed.

First review, from a real tracked change in a Git repository:

  pointbreak capture --summary \"<what changed>\"
  pointbreak inspect --open

That opens the local, read-only Review. The Getting Started guide continues
with the complete paired author/reviewer loop:
https://github.com/withpointbreak/pointbreak/blob/main/docs/getting-started.md

Recovery:
  wrong repository or store    pointbreak store paths --repo <repo> --format text
  migration required           inspect state with pointbreak change profile --repo <repo>
  find legacy captured work    pointbreak revision list, then pass --revision <id>
  select exact current work    pointbreak change select <change-id>
  replace an earlier call      pointbreak assessment add --replaces <assessment-id>
  commit landed after review   pointbreak change select <change-id> --revision <revision-id>
                               --source commit:<oid>, then association land with that cursor";

#[derive(Debug, Parser)]
#[command(
    name = "pointbreak",
    bin_name = "pointbreak",
    version = pointbreak::documents::VERSION_DISPLAY,
    about = "Durable, local-first review record for code changes",
    long_about = ROOT_LONG_ABOUT
)]
struct Cli {
    #[command(flatten)]
    tracing: TracingArgs,

    #[cfg(feature = "longitudinal-counting")]
    #[arg(long, global = true, hide = true)]
    longitudinal_counting: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[cfg(feature = "longitudinal-counting")]
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LongitudinalCliCountingRequest {
    run_identity: String,
    context: pointbreak::bench_support::longitudinal::LongitudinalCounterReceiptContextV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interaction_context:
        Option<pointbreak::bench_support::longitudinal::InteractionPerformanceExpectedContextV1>,
    receipt_path: std::path::PathBuf,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Record and read the current review call (the Call stage)
    Assessment(Box<assessment::AssessmentArgs>),
    /// Record where reviewed work landed: commit and ref associations on the same revision
    Association(Box<association::AssociationArgs>),
    /// List what still needs an actor's judgment across the review record
    Attention(attention::AttentionArgs),
    Capture(capture::CaptureArgs),
    /// Read stable Changes and their exact captured Revisions
    Change(change::ChangeArgs),
    Diff(diff::DiffArgs),
    Endorse(endorse::EndorseArgs),
    /// Record explicit context continuity between exact Revisions.
    Fact(fact::FactArgs),
    History(history::HistoryArgs),
    /// Inspect actor identity, delegation, and attestations
    Identity(identity::IdentityArgs),
    /// Open, read, and respond to durable review questions (the Questions stage)
    InputRequest(Box<input_request::InputRequestArgs>),
    Inspect(inspect::InspectArgs),
    /// Manage signing keys, enrollment, and trust staging
    Key(key::KeyArgs),
    /// Record and read review claims (the Claims stage)
    Observation(Box<observation::ObservationArgs>),
    /// List and show captured revisions (the Work stage)
    Revision(revision::RevisionArgs),
    /// Inspect and manage the resolved Pointbreak store
    Store(store::StoreArgs),
    /// Summarize recorded review cycles for this store
    Summary(summary::SummaryArgs),
    /// Record and read validation evidence (the Evidence stage)
    Validation(validation::ValidationArgs),
    Version(version::VersionArgs),
}

pub(crate) fn run_main() -> ExitCode {
    with_process_io(|stdout, stderr| run_with_io(std::env::args_os(), stdout, stderr))
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn run_owned_change(arguments: Vec<OsString>) -> ExitCode {
    with_process_io(|stdout, stderr| {
        let raw_args: Vec<_> = std::iter::once(OsString::from("pointbreak"))
            .chain(arguments)
            .collect();
        let cli = match Cli::try_parse_from(raw_args.clone()) {
            Ok(cli) => cli,
            Err(error) => {
                let _ = writeln!(stderr, "{error}");
                return ExitCode::from(2);
            }
        };
        #[cfg(feature = "longitudinal-counting")]
        let cli = {
            let mut cli = cli;
            if let Some(encoded) = cli.longitudinal_counting.take() {
                return run_counted_cli_with_dispatch(
                    cli,
                    stdout,
                    stderr,
                    &encoded,
                    &raw_args,
                    |cli, stdout, stderr, _| dispatch_owned_change(cli, stdout, stderr),
                );
            }
            cli
        };
        match dispatch_owned_change(cli, stdout, stderr) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                let _ = writeln!(stderr, "{error}");
                ExitCode::from(2)
            }
        }
    })
}

#[cfg(any(target_os = "macos", windows))]
fn dispatch_owned_change(
    cli: Cli,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<(), Box<dyn std::error::Error>> {
    // The real parser and signing handler, without tracing workers, legacy
    // preflight or a derived coordinator. Counting uses the existing observer.
    pointbreak::git::validate_backend_selector()?;
    match cli.command {
        Command::Change(args) => change::run_owned_mutation(args, stdout, stderr),
        #[cfg(any(target_os = "macos", windows))]
        Command::Observation(args) => observation::run_owned(*args, stdout, stderr),
        _ => {
            Err("private owner admits only change create, change capture or observation add".into())
        }
    }
}

fn with_process_io<T>(run: impl FnOnce(&mut dyn Write, &mut dyn Write) -> T) -> T {
    let mut stdout = std::io::stdout().lock();
    // Derived-access workers may emit diagnostics while command-local runtime
    // handles are being dropped. Let stderr lock per write so a worker can
    // finish before the main thread joins it during shutdown.
    let mut stderr = std::io::stderr();
    run(&mut stdout, &mut stderr)
}

fn run_with_io<I, S>(args: I, stdout: &mut dyn Write, stderr: &mut dyn Write) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let invalid_subcommand_hint = invalid_subcommand_hint(&args);
    let cli = match Cli::try_parse_from(args.clone()) {
        Ok(cli) => cli,
        Err(error) => {
            let exit = if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                let _ = write!(stdout, "{error}");
                ExitCode::SUCCESS
            } else {
                let _ = writeln!(stderr, "{error}");
                if error.kind() == ErrorKind::InvalidSubcommand
                    && let Some(hint) = invalid_subcommand_hint
                {
                    let _ = writeln!(stderr, "\n{hint}");
                }
                ExitCode::FAILURE
            };
            return exit;
        }
    };

    #[cfg(feature = "longitudinal-counting")]
    {
        let mut cli = cli;
        if let Some(encoded) = cli.longitudinal_counting.take() {
            return run_counted_cli(cli, stdout, stderr, &encoded, &args);
        }
        result_exit_code(run_cli(cli, stdout, stderr, &args), stderr)
    }

    #[cfg(not(feature = "longitudinal-counting"))]
    match run_cli(cli, stdout, stderr, &args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(stderr, "{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod process_io_tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn command_lifetime_does_not_hold_the_process_stderr_lock() {
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let (worker, acquired_while_command_io_was_live) = with_process_io(|_, _| {
            let worker = std::thread::spawn(move || {
                let stderr = std::io::stderr();
                let _lock = stderr.lock();
                acquired_tx.send(()).expect("report acquired stderr lock");
            });
            let acquired = acquired_rx.recv_timeout(Duration::from_secs(2)).is_ok();
            (worker, acquired)
        });

        worker.join().expect("stderr-lock worker completes");
        assert!(
            acquired_while_command_io_was_live,
            "the command I/O lifetime must not hold stderr across a worker join"
        );
    }
}

/// Total admission classification for the invocation-scoped public-read seam.
///
/// The catalog is intentionally private to the binary: it classifies parsed
/// command semantics, while the session library will only receive an opaque
/// repository-bound context after a qualified route has been selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InvocationReadCatalogV1 {
    Qualified(InvocationReadRouteV1),
    LegacyPreflight(LegacyPreflightKindV1),
    Exempt(InvocationReadExemptV1),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InvocationReadRouteV1 {
    AssessmentCurrentResult,
    AssessmentCurrentSummary,
    InputRequestOpenAllTracks,
    ObservationReviewerList,
    ValidationReviewerList,
    AttentionCurrentOrFallback,
    RevisionShowDetail,
}

impl InvocationReadRouteV1 {
    const FACT_READS: [Self; 5] = [
        Self::AssessmentCurrentResult,
        Self::AssessmentCurrentSummary,
        Self::InputRequestOpenAllTracks,
        Self::ObservationReviewerList,
        Self::ValidationReviewerList,
    ];

    fn is_fact_read(self) -> bool {
        Self::FACT_READS.contains(&self)
    }

    #[cfg(feature = "longitudinal-counting")]
    const fn interaction_route_v1(
        self,
    ) -> pointbreak::bench_support::longitudinal::InteractionRouteV1 {
        use pointbreak::bench_support::longitudinal::InteractionRouteV1 as Route;

        match self {
            Self::AssessmentCurrentResult => Route::AssessmentCurrentResult,
            Self::AssessmentCurrentSummary => Route::AssessmentCurrentSummary,
            Self::InputRequestOpenAllTracks => Route::InputRequestOpenAllTracks,
            Self::ObservationReviewerList => Route::ObservationReviewerList,
            Self::ValidationReviewerList => Route::ValidationReviewerList,
            Self::AttentionCurrentOrFallback => Route::AttentionCurrentOrFallback,
            Self::RevisionShowDetail => Route::RevisionShowDetail,
        }
    }
}

#[cfg_attr(not(feature = "longitudinal-counting"), allow(dead_code))]
struct QualifiedInvocationReadV1<'a> {
    route: InvocationReadRouteV1,
    repo: &'a std::path::Path,
    revision: Option<&'a str>,
    track: Option<&'a str>,
    explicit_format: Option<output::OutputFormat>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LegacyPreflightKindV1 {
    Unqualified,
    ExplicitExhaustive,
    /// A bounded page that serves from the published derived projection or
    /// falls back to a complete, capability-validated fold. Its admission is
    /// answered by the bounded capability-pair probe, so the fence never walks
    /// the Journal ahead of a read that does not need it.
    BoundedDerivedRead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InvocationReadExemptV1 {
    VersionControl,
    OwnCapabilityBoundary,
}

fn classify_invocation_read_v1(cli: &Cli) -> InvocationReadCatalogV1 {
    use InvocationReadCatalogV1::{Exempt, LegacyPreflight, Qualified};

    if let Some(qualified) = qualified_invocation_read_v1(cli) {
        return Qualified(qualified.route);
    }
    match &cli.command {
        Command::History(args) if args.bounded_derived_read_v1() => {
            LegacyPreflight(LegacyPreflightKindV1::BoundedDerivedRead)
        }
        Command::Attention(args) if args.bounded_derived_read_v1() => {
            LegacyPreflight(LegacyPreflightKindV1::BoundedDerivedRead)
        }
        Command::Revision(args) if args.bounded_derived_read_v1() => {
            LegacyPreflight(LegacyPreflightKindV1::BoundedDerivedRead)
        }
        Command::History(_) => LegacyPreflight(LegacyPreflightKindV1::ExplicitExhaustive),
        Command::Store(args) => args.invocation_read_catalog_v1(),
        Command::Version(_) => Exempt(InvocationReadExemptV1::VersionControl),
        Command::Change(_) | Command::Identity(_) | Command::Inspect(_) | Command::Key(_) => {
            Exempt(InvocationReadExemptV1::OwnCapabilityBoundary)
        }
        Command::Assessment(_)
        | Command::Association(_)
        | Command::Attention(_)
        | Command::Capture(_)
        | Command::Diff(_)
        | Command::Endorse(_)
        | Command::Fact(_)
        | Command::InputRequest(_)
        | Command::Observation(_)
        | Command::Revision(_)
        | Command::Summary(_)
        | Command::Validation(_) => LegacyPreflight(LegacyPreflightKindV1::Unqualified),
    }
}

fn qualified_invocation_read_v1(cli: &Cli) -> Option<QualifiedInvocationReadV1<'_>> {
    match &cli.command {
        Command::Assessment(args) => args.qualified_invocation_read_v1(),
        Command::Attention(args) => args.qualified_invocation_read_v1(),
        Command::InputRequest(args) => args.qualified_invocation_read_v1(),
        Command::Observation(args) => args.qualified_invocation_read_v1(),
        Command::Revision(args) => args.qualified_invocation_read_v1(),
        Command::Validation(args) => args.qualified_invocation_read_v1(),
        _ => None,
    }
}

/// Fence ordinary public product commands at the L2 capability boundary.
///
/// The `change` family owns the typed profile/migration-plan responses and its
/// writers already require L2. Store placement/key/version operations do not
/// consume Journal semantics. Inspector exposes the typed v2 profile while its
/// semantic routes apply their own capability gates. Every other public command
/// must refuse L0/M1 before its adapter can read or mutate domain state.
fn preflight_public_store_capability(
    cli: &Cli,
    args: &[OsString],
) -> Result<Option<pointbreak::session::PublicReadCommandContextV1>, Box<dyn std::error::Error>> {
    use legacy_admission::{
        LegacyAdmissionSurfaceV1, LegacyAdmissionVerdictV1, legacy_admission_v1,
    };

    let catalog = classify_invocation_read_v1(cli);
    if matches!(catalog, InvocationReadCatalogV1::Exempt(_)) {
        return Ok(None);
    }
    if matches!(
        catalog,
        InvocationReadCatalogV1::Qualified(route)
            if route.is_fact_read()
                || route == InvocationReadRouteV1::AttentionCurrentOrFallback
                || route == InvocationReadRouteV1::RevisionShowDetail
    ) {
        let qualified = qualified_invocation_read_v1(cli)
            .expect("the typed catalog preserves the qualified read shape");
        return Ok(Some(
            pointbreak::session::prepare_public_read_command_context_v1(qualified.repo)?,
        ));
    }
    #[cfg(feature = "longitudinal-counting")]
    let _phase = pointbreak::bench_support::longitudinal::enter_derived_access_phase_v1(
        pointbreak::bench_support::longitudinal::LongitudinalDerivedAccessPhaseV1::CliCapabilityPreflightH1,
    );

    let repo = args
        .windows(2)
        .find(|window| window[0] == "--repo")
        .map(|window| std::path::PathBuf::from(&window[1]))
        .or_else(|| {
            args.iter().find_map(|arg| {
                arg.to_str()
                    .and_then(|arg| arg.strip_prefix("--repo="))
                    .map(std::path::PathBuf::from)
            })
        })
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    // A bounded derived read never consumes a Journal record it has not
    // validated: the published projection re-proves its capability pair and
    // authority stamp, and the authoritative fallback runs the complete
    // validator before decoding. Admission alone is a bounded point read.
    let capability = if catalog
        == InvocationReadCatalogV1::LegacyPreflight(LegacyPreflightKindV1::BoundedDerivedRead)
    {
        Some(pointbreak::session::bounded_store_capability_status_for_repo(repo)?)
    } else {
        pointbreak::session::activated_store_capability_for_repo(repo)?
            .map(|inspection| inspection.status)
    };
    match legacy_admission_v1(
        LegacyAdmissionSurfaceV1::PublicCliCommand,
        capability.as_ref(),
    ) {
        LegacyAdmissionVerdictV1::Serve => Ok(None),
        LegacyAdmissionVerdictV1::RefuseMigrationRequired => Err(
            "migration_required; this command requires an explicit completed store migration"
                .into(),
        ),
        LegacyAdmissionVerdictV1::RefuseMigrationInProgress => {
            Err("migration_in_progress; this command refuses partial Change authority".into())
        }
        LegacyAdmissionVerdictV1::RefuseReaderUpgrade => Err(
            "reader_upgrade_required; this command cannot consume the activated Change cohort"
                .into(),
        ),
    }
}

#[cfg(test)]
mod invocation_read_catalog_tests {
    use super::*;

    const FULL_REVISION: &str = concat!(
        "rev:sha256:",
        "1111111111111111111111111111111111111111111111111111111111111111"
    );

    fn classify(arguments: &str) -> InvocationReadCatalogV1 {
        let cli =
            Cli::try_parse_from(std::iter::once("pointbreak").chain(arguments.split_whitespace()))
                .unwrap_or_else(|error| panic!("fixture {arguments:?} must parse: {error}"));
        classify_invocation_read_v1(&cli)
    }

    #[test]
    fn exact_semantic_shapes_are_the_only_qualified_routes() {
        use InvocationReadCatalogV1::{LegacyPreflight, Qualified};
        use InvocationReadRouteV1 as Route;

        for (arguments, expected) in [
            (
                format!(
                    "assessment show --repo /tmp/a --exact-revision {FULL_REVISION} --track agent:r"
                ),
                Route::AssessmentCurrentResult,
            ),
            (
                format!(
                    "assessment show --include-summary --track agent:r --exact-revision {FULL_REVISION} --repo /tmp/b --format json-pretty"
                ),
                Route::AssessmentCurrentSummary,
            ),
            (
                format!(
                    "input-request list --exact-revision {FULL_REVISION} --status open --format text"
                ),
                Route::InputRequestOpenAllTracks,
            ),
            (
                format!(
                    "observation list --track agent:r --exact-revision {FULL_REVISION} --format json"
                ),
                Route::ObservationReviewerList,
            ),
            (
                format!("validation list --exact-revision {FULL_REVISION} --track agent:r"),
                Route::ValidationReviewerList,
            ),
            (
                format!("attention list --revision {FULL_REVISION} --repo /tmp/c --format text"),
                Route::AttentionCurrentOrFallback,
            ),
        ] {
            assert_eq!(classify(&arguments), Qualified(expected), "{arguments}");
        }

        for arguments in [
            format!("assessment show --exact-revision {FULL_REVISION} --track agent:r --all"),
            format!("assessment show --exact-revision {FULL_REVISION}"),
            format!("assessment show --revision {FULL_REVISION} --track agent:r"),
            format!("input-request list --exact-revision {FULL_REVISION} --status all"),
            format!("input-request list --exact-revision {FULL_REVISION} --include-body"),
            format!(
                "input-request list --exact-revision {FULL_REVISION} --track agent:r --status open"
            ),
            format!(
                "input-request list --exact-revision {FULL_REVISION} --mode operative --status open"
            ),
            format!(
                "input-request list --exact-revision {FULL_REVISION} --file src/lib.rs --status open"
            ),
            format!("input-request list --revision {FULL_REVISION} --status open"),
            format!(
                "observation list --exact-revision {FULL_REVISION} --track agent:r --tag security"
            ),
            format!(
                "observation list --exact-revision {FULL_REVISION} --track agent:r --file src/lib.rs"
            ),
            format!(
                "observation list --exact-revision {FULL_REVISION} --track agent:r --include-body"
            ),
            format!("observation list --exact-revision {FULL_REVISION}"),
            format!("observation list --revision {FULL_REVISION} --track agent:r"),
            format!(
                "validation list --exact-revision {FULL_REVISION} --track agent:r --status passed"
            ),
            format!(
                "validation list --exact-revision {FULL_REVISION} --track agent:r --include-body"
            ),
            format!("validation list --exact-revision {FULL_REVISION}"),
            format!("validation list --revision {FULL_REVISION} --track agent:r"),
        ] {
            assert_eq!(
                classify(&arguments),
                LegacyPreflight(LegacyPreflightKindV1::Unqualified),
                "{arguments}",
            );
        }
    }

    #[test]
    fn revision_show_full_id_shapes_are_the_only_qualified_revision_routes() {
        use InvocationReadCatalogV1::Qualified;

        for arguments in [
            format!("revision show {FULL_REVISION}"),
            format!("revision show {FULL_REVISION} --repo /tmp/a"),
            format!("revision show {FULL_REVISION} --track agent:r"),
            format!("revision show {FULL_REVISION} --include-body"),
            format!("revision show {FULL_REVISION} --integration-ref origin/main"),
            format!("revision show {FULL_REVISION} --format json"),
            format!("revision show {FULL_REVISION} --format json-pretty"),
            format!("revision show {FULL_REVISION} --format text"),
            format!(
                "revision show {FULL_REVISION} --repo /tmp/b --track agent:r --include-body \
                 --integration-ref origin/main --format json-pretty"
            ),
        ] {
            assert_eq!(
                classify(&arguments),
                Qualified(InvocationReadRouteV1::RevisionShowDetail),
                "{arguments} must classify as the qualified revision detail route"
            );
        }
    }

    #[test]
    fn revision_legacy_shapes_keep_their_unqualified_classification() {
        use InvocationReadCatalogV1::LegacyPreflight;

        let mut legacy = vec![
            "revision show".to_owned(),
            "revision show --repo /tmp/a".to_owned(),
            "revision list".to_owned(),
            "revision list --repo /tmp/a".to_owned(),
        ];
        for selector in [
            "11111111",
            "rev:11111111",
            "deadbeef",
            "abc",
            "not-hex",
            "obj:11111111",
        ] {
            legacy.push(format!("revision show {selector}"));
            legacy.push(format!("revision show {selector} --include-body"));
        }
        for arguments in legacy {
            assert_eq!(
                classify(&arguments),
                LegacyPreflight(LegacyPreflightKindV1::Unqualified),
                "{arguments}",
            );
        }
    }

    #[test]
    fn bounded_derived_pages_take_the_bounded_admission_probe() {
        use InvocationReadCatalogV1::LegacyPreflight;
        use LegacyPreflightKindV1::{BoundedDerivedRead, ExplicitExhaustive, Unqualified};

        for arguments in [
            "history --repo /tmp/a --limit 1",
            "history --tail 2 --format text",
            "history --limit 3 --cursor opaque --track agent:r --event-type revision-captured",
            "attention list",
            "attention list --repo /tmp/a --format json-pretty",
            "revision list --limit 5",
            "revision list --repo /tmp/a --limit 1 --cursor opaque --format text",
        ] {
            assert_eq!(
                classify(arguments),
                LegacyPreflight(BoundedDerivedRead),
                "{arguments}",
            );
        }
        assert_eq!(
            classify(&format!("history --limit 1 --revision {FULL_REVISION}")),
            LegacyPreflight(BoundedDerivedRead),
        );
        // Shapes the routes themselves send to an exhaustive read keep the
        // complete Journal inspection at the fence. An abbreviated revision
        // resolves through the identifier index, which reads the Journal.
        for (arguments, expected) in [
            ("history --repo /tmp/a", ExplicitExhaustive),
            ("history --limit 1 --watch", ExplicitExhaustive),
            ("history --limit 1 --ref main", ExplicitExhaustive),
            (
                "history --limit 1 --filter type:assessment",
                ExplicitExhaustive,
            ),
            ("history --limit 1 --revision abc", ExplicitExhaustive),
            (
                "history --limit 1 --revision rev:11111111",
                ExplicitExhaustive,
            ),
            ("attention list --revision abc", Unqualified),
            ("revision list --limit 5 --unreachable", Unqualified),
            ("revision list --limit 5 --ref main", Unqualified),
            ("revision list --limit 5 --filter tag:x", Unqualified),
            (
                "revision list --limit 5 --integration-ref origin/main",
                Unqualified,
            ),
        ] {
            assert_eq!(
                classify(arguments),
                LegacyPreflight(expected),
                "{arguments}"
            );
        }
    }

    #[test]
    fn fragments_and_selector_errors_never_enter_the_qualified_lane() {
        use InvocationReadCatalogV1::LegacyPreflight;

        for selector in [
            "11111111",
            "rev:11111111",
            "deadbeef",
            "abc",
            "not-hex",
            "obj:11111111",
        ] {
            for arguments in [
                format!("assessment show --exact-revision {selector} --track agent:r"),
                format!(
                    "assessment show --include-summary --exact-revision {selector} --track agent:r"
                ),
                format!("input-request list --exact-revision {selector} --status open"),
                format!("observation list --exact-revision {selector} --track agent:r"),
                format!("validation list --exact-revision {selector} --track agent:r"),
                format!("attention list --revision {selector}"),
            ] {
                assert_eq!(
                    classify(&arguments),
                    LegacyPreflight(LegacyPreflightKindV1::Unqualified),
                    "{arguments}",
                );
            }
        }
    }

    #[test]
    fn presentation_and_repository_selection_do_not_change_membership() {
        use InvocationReadCatalogV1::Qualified;
        use InvocationReadRouteV1::AssessmentCurrentResult;

        for arguments in [
            format!(
                "assessment show --exact-revision {FULL_REVISION} --track agent:r --repo /tmp/default"
            ),
            format!(
                "assessment show --exact-revision {FULL_REVISION} --track agent:r --repo /tmp/a --format json"
            ),
            format!(
                "assessment show --exact-revision {FULL_REVISION} --track agent:r --repo /tmp/b --format json-pretty"
            ),
            format!(
                "assessment show --exact-revision {FULL_REVISION} --track agent:r --repo /tmp/c --format text"
            ),
        ] {
            assert_eq!(classify(&arguments), Qualified(AssessmentCurrentResult));
        }
    }

    #[test]
    fn version_exempt_and_named_exhaustive_operations_are_distinct() {
        use InvocationReadCatalogV1::{Exempt, LegacyPreflight};

        assert_eq!(
            classify("version --format text"),
            Exempt(InvocationReadExemptV1::VersionControl),
        );
        for arguments in [
            "history --repo /tmp/repo",
            "store status --repo /tmp/repo",
            "store derived status --repo /tmp/repo",
            "store derived build --repo /tmp/repo",
            "store derived rebuild --repo /tmp/repo",
            "store migrate --repo /tmp/repo",
            "store remove --repo /tmp/repo --revision rev:one",
            "store compact --repo /tmp/repo --dry-run",
        ] {
            assert_eq!(
                classify(arguments),
                LegacyPreflight(LegacyPreflightKindV1::ExplicitExhaustive),
                "{arguments}",
            );
        }
    }

    #[test]
    fn every_store_subcommand_keeps_its_existing_preflight_posture() {
        use InvocationReadCatalogV1::{Exempt, LegacyPreflight};
        use InvocationReadExemptV1::OwnCapabilityBoundary;
        use LegacyPreflightKindV1::ExplicitExhaustive;

        for arguments in [
            "store paths --repo /tmp/repo",
            "store mode show --repo /tmp/repo",
            "store list",
            "store forget slug",
            "store unlink --repo /tmp/repo",
        ] {
            assert_eq!(
                classify(arguments),
                Exempt(OwnCapabilityBoundary),
                "{arguments}",
            );
        }
        for arguments in [
            "store status",
            "store derived status",
            "store derived build",
            "store derived rebuild",
            "store migrate",
            "store link --dry-run",
            "store remove --revision rev:one",
            "store gc --dry-run",
            "store compact --dry-run",
        ] {
            assert_eq!(
                classify(arguments),
                LegacyPreflight(ExplicitExhaustive),
                "{arguments}",
            );
        }
    }

    #[cfg(feature = "longitudinal-counting")]
    #[test]
    fn diagnostic_classifier_uses_the_typed_catalog_for_frozen_routes() {
        use std::collections::BTreeMap;

        use pointbreak::bench_support::longitudinal::{
            InteractionExecutionIdentityV1, InteractionPerformanceExpectedContextV1,
            InteractionRouteV1, InteractionSetupExpectationV1,
        };

        let revision = format!("rev:sha256:{}", "1".repeat(64));
        let arguments = vec![
            "assessment".to_owned(),
            "show".to_owned(),
            "--track".to_owned(),
            "agent:reviewer".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
            "--exact-revision".to_owned(),
            revision.clone(),
            "--repo".to_owned(),
            "/tmp/reordered".to_owned(),
        ];
        let expected = InteractionPerformanceExpectedContextV1 {
            execution: InteractionExecutionIdentityV1 {
                source_commit: "a".repeat(40),
                source_tree: "b".repeat(40),
                cargo_lock_sha256: "c".repeat(64),
                binary_path: "/tmp/pointbreak".to_owned(),
                binary_sha256: "d".repeat(64),
                build_profile: "debug".to_owned(),
                rustc_version: "rustc test".to_owned(),
                features: vec!["longitudinal-counting".to_owned()],
            },
            route: InteractionRouteV1::AssessmentCurrentResult,
            arguments: arguments.clone(),
            setup_expectation: InteractionSetupExpectationV1::FactExplicitOff,
            fixture_identity_sha256: Some("e".repeat(64)),
            revision: Some(revision),
            track: Some("agent:reviewer".to_owned()),
            domain_actor: Some("actor:agent:test".to_owned()),
            expected_child_actors: BTreeMap::new(),
        };

        assert_eq!(
            interaction_route_for_arguments(&arguments, &expected).unwrap(),
            InteractionRouteV1::AssessmentCurrentResult,
        );
    }

    #[cfg(feature = "longitudinal-counting")]
    #[test]
    fn diagnostic_fact_catalog_is_single_sourced_with_the_product_catalog() {
        use pointbreak::bench_support::longitudinal::InteractionRouteV1;

        assert_eq!(
            InvocationReadRouteV1::FACT_READS.map(InvocationReadRouteV1::interaction_route_v1),
            InteractionRouteV1::FACT_READS,
        );
    }

    #[cfg(feature = "longitudinal-counting")]
    #[test]
    fn diagnostic_classifier_recognizes_the_change_read_shapes_without_posture_change() {
        use std::collections::BTreeMap;

        use pointbreak::bench_support::longitudinal::{
            InteractionExecutionIdentityV1, InteractionPerformanceExpectedContextV1,
            InteractionRouteV1, InteractionSetupExpectationV1,
        };

        for (subcommand, route) in [
            ("profile", InteractionRouteV1::ChangeProfileRead),
            ("list", InteractionRouteV1::ChangeListRead),
            ("attention", InteractionRouteV1::ChangeAttentionRead),
        ] {
            let arguments = vec![
                "change".to_owned(),
                subcommand.to_owned(),
                "--repo".to_owned(),
                "/tmp/change-read-contract".to_owned(),
                "--format".to_owned(),
                "json".to_owned(),
            ];
            let expected = InteractionPerformanceExpectedContextV1 {
                execution: InteractionExecutionIdentityV1 {
                    source_commit: "a".repeat(40),
                    source_tree: "b".repeat(40),
                    cargo_lock_sha256: "c".repeat(64),
                    binary_path: "/tmp/pointbreak".to_owned(),
                    binary_sha256: "d".repeat(64),
                    build_profile: "debug".to_owned(),
                    rustc_version: "rustc test".to_owned(),
                    features: vec!["longitudinal-counting".to_owned()],
                },
                route,
                arguments: arguments.clone(),
                setup_expectation: InteractionSetupExpectationV1::FactActiveCurrent,
                fixture_identity_sha256: None,
                revision: None,
                track: None,
                domain_actor: None,
                expected_child_actors: BTreeMap::new(),
            };

            assert_eq!(
                interaction_route_for_arguments(&arguments, &expected).unwrap(),
                route,
                "change {subcommand} counted shape resolves its route with an empty selector"
            );
            // The counted recognizer is harness plumbing: the invocation
            // catalog posture is unchanged.
            assert_eq!(
                classify(&arguments.join(" ")),
                InvocationReadCatalogV1::Exempt(InvocationReadExemptV1::OwnCapabilityBoundary),
                "change {subcommand} stays exempt"
            );
            // A non-JSON explicit format is not a counted shape.
            let text_arguments = arguments
                .iter()
                .map(|argument| {
                    if argument == "json" {
                        "text".to_owned()
                    } else {
                        argument.clone()
                    }
                })
                .collect::<Vec<_>>();
            assert!(
                interaction_route_for_arguments(&text_arguments, &expected).is_err(),
                "change {subcommand} text lane is rejected before dispatch"
            );
        }
    }
}

#[cfg(feature = "longitudinal-counting")]
fn result_exit_code(
    result: Result<(), Box<dyn std::error::Error>>,
    stderr: &mut dyn Write,
) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(stderr, "{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(feature = "longitudinal-counting")]
fn run_counted_cli(
    cli: Cli,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    encoded: &str,
    raw_args: &[OsString],
) -> ExitCode {
    run_counted_cli_with_dispatch(cli, stdout, stderr, encoded, raw_args, run_cli)
}

#[cfg(feature = "longitudinal-counting")]
fn run_counted_cli_with_dispatch<F>(
    cli: Cli,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    encoded: &str,
    raw_args: &[OsString],
    dispatch: F,
) -> ExitCode
where
    F: FnOnce(
        Cli,
        &mut dyn Write,
        &mut dyn Write,
        &[OsString],
    ) -> Result<(), Box<dyn std::error::Error>>,
{
    let request = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|error| error.to_string())
        .and_then(|bytes| {
            serde_json::from_slice::<LongitudinalCliCountingRequest>(&bytes)
                .map_err(|error| error.to_string())
        });
    let request = match request {
        Ok(request) => request,
        Err(error) => {
            let _ = writeln!(stderr, "invalid longitudinal counting request: {error}");
            return ExitCode::FAILURE;
        }
    };
    if !request.receipt_path.is_absolute() {
        let _ = writeln!(
            stderr,
            "longitudinal counting receipt path must be absolute"
        );
        return ExitCode::FAILURE;
    }
    match request.receipt_path.try_exists() {
        Ok(false) => {}
        Ok(true) => {
            let _ = writeln!(stderr, "longitudinal counting receipt path already exists");
            return ExitCode::FAILURE;
        }
        Err(error) => {
            let _ = writeln!(
                stderr,
                "could not inspect longitudinal counting receipt path: {error}"
            );
            return ExitCode::FAILURE;
        }
    }
    let interaction = match request.interaction_context {
        Some(expected) => match validate_interaction_request(expected, raw_args, encoded) {
            Ok(interaction) => Some(interaction),
            Err(error) => {
                let _ = writeln!(stderr, "invalid interaction counting request: {error}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };
    let scope = match pointbreak::bench_support::longitudinal::LongitudinalCountingScopeV1::new(
        request.run_identity,
    ) {
        Ok(scope) => scope,
        Err(error) => {
            let _ = writeln!(stderr, "{error}");
            return ExitCode::FAILURE;
        }
    };
    if let Some((_, route)) = &interaction {
        scope.record_observed_route_once(*route);
        scope.record_execution_actor_once(
            pointbreak::bench_support::longitudinal::InteractionActorV1::RequestReader,
        );
    }
    let _guard = scope.enter();
    let (result, semantic_result_sha256) = {
        let mut counting_stdout = LongitudinalCountingWriter::new(stdout);
        let result = dispatch(cli, &mut counting_stdout, stderr, raw_args);
        let semantic_result_sha256 = counting_stdout.semantic_result_sha256();
        (result, semantic_result_sha256)
    };
    if interaction.is_some() {
        scope.record_semantic_result_sha256_once(semantic_result_sha256);
        scope.record_outcome_once(result.is_ok(), i32::from(result.is_err()));
    }
    let receipt = match interaction {
        Some((expected, _)) => scope
            .interaction_receipt(expected)
            .map_err(|error| error.to_string())
            .and_then(|receipt| write_counting_receipt(&request.receipt_path, &receipt)),
        None => {
            let mut context = request.context;
            context.success = result.is_ok();
            scope
                .receipt(context)
                .map_err(|error| error.to_string())
                .and_then(|receipt| write_counting_receipt(&request.receipt_path, &receipt))
        }
    };
    if let Err(error) = receipt {
        if let Err(product_error) = &result {
            let _ = writeln!(stderr, "{product_error}");
        }
        let _ = writeln!(
            stderr,
            "could not write longitudinal counting receipt: {error}"
        );
        return ExitCode::FAILURE;
    }
    result_exit_code(result, stderr)
}

#[cfg(feature = "longitudinal-counting")]
fn validate_interaction_request(
    expected: pointbreak::bench_support::longitudinal::InteractionPerformanceExpectedContextV1,
    raw_args: &[OsString],
    encoded: &str,
) -> Result<
    (
        pointbreak::bench_support::longitudinal::InteractionPerformanceExpectedContextV1,
        pointbreak::bench_support::longitudinal::InteractionRouteV1,
    ),
    String,
> {
    expected.validate().map_err(|error| error.to_string())?;
    let arguments = interaction_product_arguments(raw_args, encoded)?;
    if arguments != expected.arguments {
        return Err("interaction arguments do not match the actual CLI argv".to_owned());
    }
    let route = interaction_route_for_arguments(&arguments, &expected)?;
    if route != expected.route {
        return Err("interaction route does not match the actual CLI argv".to_owned());
    }
    Ok((expected, route))
}

#[cfg(feature = "longitudinal-counting")]
fn interaction_product_arguments(
    raw_args: &[OsString],
    encoded: &str,
) -> Result<Vec<String>, String> {
    let mut arguments = Vec::new();
    let mut index = 1;
    let mut hidden_request_count = 0;
    while index < raw_args.len() {
        let argument = raw_args[index]
            .to_str()
            .ok_or_else(|| "interaction CLI argv must be UTF-8".to_owned())?;
        if argument == "--longitudinal-counting" {
            let value = raw_args
                .get(index + 1)
                .and_then(|value| value.to_str())
                .ok_or_else(|| "interaction counting option requires a UTF-8 value".to_owned())?;
            if value != encoded {
                return Err(
                    "interaction counting option does not match the decoded request".to_owned(),
                );
            }
            hidden_request_count += 1;
            index += 2;
            continue;
        }
        if let Some(value) = argument.strip_prefix("--longitudinal-counting=") {
            if value != encoded {
                return Err(
                    "interaction counting option does not match the decoded request".to_owned(),
                );
            }
            hidden_request_count += 1;
            index += 1;
            continue;
        }
        arguments.push(argument.to_owned());
        index += 1;
    }
    if hidden_request_count != 1 {
        return Err("interaction counting option must occur exactly once".to_owned());
    }
    Ok(arguments)
}

#[cfg(feature = "longitudinal-counting")]
fn interaction_route_for_arguments(
    arguments: &[String],
    expected: &pointbreak::bench_support::longitudinal::InteractionPerformanceExpectedContextV1,
) -> Result<pointbreak::bench_support::longitudinal::InteractionRouteV1, String> {
    use pointbreak::bench_support::longitudinal::InteractionRouteV1 as Route;

    let cli = Cli::try_parse_from(
        std::iter::once("pointbreak").chain(arguments.iter().map(String::as_str)),
    )
    .map_err(|_| "interaction CLI argv is not one of the frozen interaction routes".to_owned())?;
    let (route, repo, revision, track) = if let Some(qualified) = qualified_invocation_read_v1(&cli)
    {
        if qualified.explicit_format != Some(output::OutputFormat::Json) {
            return Err(
                "interaction CLI argv is not one of the frozen interaction routes".to_owned(),
            );
        }
        let route = qualified.route.interaction_route_v1();
        (
            route,
            Some(qualified.repo),
            qualified.revision.map(str::to_owned),
            qualified.track,
        )
    } else if let Command::Version(args) = &cli.command
        && args.explicit_format_v1() == Some(output::OutputFormat::Json)
    {
        (Route::VersionJson, None, None, None)
    } else if let Command::Change(args) = &cli.command
        && let Some((route, repo, revision)) = args.interaction_route_v1()
    {
        // The exact Change-read routes carry one positional Revision through
        // the expected context; the other six carry none. No Change route
        // carries a track selector, and the exempt invocation posture stays
        // unchanged.
        (
            route,
            Some(repo),
            revision.map(|revision| revision.as_str().to_owned()),
            None,
        )
    } else {
        return Err("interaction CLI argv is not one of the frozen interaction routes".to_owned());
    };
    if let Some(repo) = repo
        && !repo.is_absolute()
    {
        return Err("interaction route repository path must be absolute".to_owned());
    }
    if route != expected.route {
        return Ok(route);
    }
    if revision.as_deref() != expected.revision.as_deref() {
        return Err("interaction route Revision does not match expected context".to_owned());
    }
    if track != expected.track.as_deref() {
        return Err("interaction route track does not match expected context".to_owned());
    }
    Ok(route)
}

#[cfg(feature = "longitudinal-counting")]
fn write_counting_receipt<T: serde::Serialize>(
    path: &std::path::Path,
    receipt: &T,
) -> Result<(), String> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| error.to_string())?;
    serde_json::to_writer(&mut file, receipt).map_err(|error| error.to_string())?;
    file.write_all(b"\n").map_err(|error| error.to_string())
}

#[cfg(feature = "longitudinal-counting")]
struct LongitudinalCountingWriter<'a> {
    inner: &'a mut dyn Write,
    semantic_sha256: Sha256,
}

#[cfg(feature = "longitudinal-counting")]
impl<'a> LongitudinalCountingWriter<'a> {
    fn new(inner: &'a mut dyn Write) -> Self {
        Self {
            inner,
            semantic_sha256: Sha256::new(),
        }
    }

    fn semantic_result_sha256(&self) -> String {
        format!("{:x}", self.semantic_sha256.clone().finalize())
    }
}

#[cfg(feature = "longitudinal-counting")]
impl Write for LongitudinalCountingWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.semantic_sha256.update(&bytes[..written]);
        pointbreak::bench_support::longitudinal::record_response_bytes(written);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// A predicate over the raw argv that recognizes an invalid command path.
enum HintPredicate {
    /// The command path immediately after the program name. Unlike an adjacent
    /// window, this cannot match later argument values.
    LeadingPath(&'static [&'static str]),
    /// Two or three adjacent argv tokens, e.g. `["review", "revisions"]`.
    AdjacentWindow(&'static [&'static str]),
    /// The first non-flag argv token — the attempted subcommand. Used for the
    /// bare-family retirements, e.g. a stale `pointbreak review …`.
    LeadingToken(&'static str),
}

impl HintPredicate {
    fn matches(&self, tokens: &[&str]) -> bool {
        match self {
            HintPredicate::LeadingPath(path) => tokens
                .get(1..)
                .is_some_and(|command_args| command_args.starts_with(path)),
            HintPredicate::AdjacentWindow(seq) => tokens
                .windows(seq.len())
                .any(|window| window.iter().zip(seq.iter()).all(|(a, b)| a == b)),
            HintPredicate::LeadingToken(name) => tokens
                .iter()
                .skip(1) // skip the program name
                .find(|token| !token.starts_with('-'))
                .is_some_and(|token| token == name),
        }
    }
}

/// Invalid-subcommand recovery hints, evaluated in order (first match wins).
/// Keep specific path/window rows before general `LeadingToken` rows so a stale
/// `pointbreak review <verb>` gets the verb-specific hint rather than the family hint.
/// Family/rename tasks append rows; they never change this mechanism.
const INVALID_SUBCOMMAND_HINTS: &[(HintPredicate, &str)] = &[
    (
        HintPredicate::LeadingPath(&["assessment", "replace"]),
        "Use `pointbreak assessment add --replaces <assessment-id>`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["identity", "enroll"]),
        "Use `pointbreak identity delegate <AGENT> --principal <P>`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "assessment"]),
        "Use `pointbreak assessment` instead of `pointbreak review assessment`.",
    ),
    // The association compounds collapsed to `record`/`withdraw`; the four
    // verb-specific triples must precede the family pair so they win first.
    (
        HintPredicate::AdjacentWindow(&["review", "association", "associate-commit"]),
        "Use `pointbreak association record --commit <oid>` (or `--ref <name> --head <oid>`).",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "association", "associate-ref"]),
        "Use `pointbreak association record --ref <name> --head <oid>` (or `--commit <oid>`).",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "association", "withdraw-commit"]),
        "Use `pointbreak association withdraw <ASSOCIATION_ID>`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "association", "withdraw-ref"]),
        "Use `pointbreak association withdraw <ASSOCIATION_ID>`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "association"]),
        "The `association` family is now top-level; use \
         `pointbreak association record|withdraw|list`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "capture"]),
        "Use `pointbreak capture` instead of `pointbreak review capture`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "endorse"]),
        "Use `pointbreak endorse` instead of `pointbreak review endorse`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "history"]),
        "Use `pointbreak history` instead of `pointbreak review history`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "input-request", "fetch"]),
        "Use `pointbreak input-request show <ID>`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["input-request", "fetch"]),
        "Use `pointbreak input-request show <ID>`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "input-request"]),
        "The `input-request` family is now top-level; use \
         `pointbreak input-request open|list|show|respond`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "observation"]),
        "Use `pointbreak observation` instead of `pointbreak review observation`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "revisions"]),
        "Use `pointbreak revision list`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "show"]),
        "Use `pointbreak revision show [REVISION]`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "validation"]),
        "Use `pointbreak validation` instead of `pointbreak review validation`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "intervention"]),
        "Use `pointbreak input-request` instead of `pointbreak review intervention`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "lineage"]),
        "`pointbreak review lineage` is removed; use stable Change cursors with \
         `pointbreak capture --review-cursor <token> --advance replace|parallel`.",
    ),
    (
        HintPredicate::AdjacentWindow(&["review", "unit"]),
        "`pointbreak review unit` is removed; list with `pointbreak revision list` \
         and show one with `pointbreak revision show <revision>`.",
    ),
    // The catch-all for the retired `review` namespace; must stay LAST among the
    // review rows so every verb-specific window above wins first.
    (
        HintPredicate::LeadingToken("review"),
        "The `review` family flattened to the top level. Use `pointbreak capture`, \
         `pointbreak revision list`, `pointbreak revision show`, `pointbreak observation …`, etc.",
    ),
    (
        HintPredicate::LeadingToken("keys"),
        "The `keys` family is now `key`. Use `pointbreak key <sub>`.",
    ),
    // The legacy working-tree surfaces, retired end-to-end (ADR-0030 second
    // amendment). Bare `show` stays unassigned per ADR-0030 Decision 3.
    (
        HintPredicate::LeadingToken("dump"),
        "`pointbreak dump` is retired. Read a captured revision's diff with `pointbreak diff`, \
         inspect deeply with `pointbreak inspect`, or read the review record with \
         `pointbreak revision show` (add `--format text` for the digest).",
    ),
    (
        HintPredicate::LeadingToken("show"),
        "`pointbreak show` is retired. Read a captured revision's diff with `pointbreak diff`, \
         inspect deeply with `pointbreak inspect`, or read the review record with \
         `pointbreak revision show` (add `--format text` for the digest).",
    ),
    (
        HintPredicate::LeadingToken("notes"),
        "The `notes` family is retired and sidecar notes are no longer imported. \
         Record review facts with `pointbreak observation add` and read them with \
         `pointbreak revision show` or `pointbreak inspect`.",
    ),
];

/// A recovery hint surfaced after clap's invalid-subcommand error.
fn invalid_subcommand_hint(args: &[OsString]) -> Option<&'static str> {
    let tokens: Vec<&str> = args.iter().filter_map(|arg| arg.to_str()).collect();
    INVALID_SUBCOMMAND_HINTS
        .iter()
        .find(|(predicate, _)| predicate.matches(&tokens))
        .map(|(_, hint)| *hint)
}

fn run_cli(
    cli: Cli,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    raw_args: &[OsString],
) -> Result<(), Box<dyn std::error::Error>> {
    // The single validation boundary for the git-backend selector: every
    // subcommand flows through here, so an invalid `POINTBREAK_GIT_BACKEND`
    // surfaces one actionable error before any git operation runs.
    pointbreak::git::validate_backend_selector()?;
    crate::cli_tracing::init_tracing(&cli.tracing)?;
    let mut public_read_context = preflight_public_store_capability(&cli, raw_args)?;
    let advisory_repo = write_store_repo(&cli.command).map(std::path::Path::to_path_buf);

    let result = match cli.command {
        Command::Assessment(args) => match public_read_context.take() {
            Some(context) => assessment::run_with_public_read_context(*args, context, stdout),
            None => assessment::run(*args, stdout, stderr),
        },
        Command::Association(args) => association::run(*args, stdout, stderr),
        Command::Attention(args) => match public_read_context.take() {
            Some(context) => attention::run_with_public_read_context(args, context, stdout),
            None => attention::run(args, stdout),
        },
        Command::Capture(args) => capture::run(args, &cli.tracing, stdout, stderr),
        Command::Change(args) => change::run(args, stdout, stderr),
        Command::Diff(args) => diff::run(args, stdout),
        Command::Endorse(args) => endorse::run(args, stdout, stderr),
        Command::Fact(args) => fact::run(args, stdout, stderr),
        Command::History(args) => history::run(args, stdout),
        Command::Identity(args) => identity::run(args, stdout, stderr),
        Command::InputRequest(args) => match public_read_context.take() {
            Some(context) => input_request::run_with_public_read_context(*args, context, stdout),
            None => input_request::run(*args, stdout, stderr),
        },
        Command::Inspect(args) => inspect::run(args, stdout),
        Command::Key(args) => key::run(args, stdout),
        Command::Observation(args) => match public_read_context.take() {
            Some(context) => observation::run_with_public_read_context(*args, context, stdout),
            None => observation::run(*args, stdout, stderr),
        },
        Command::Revision(args) => match public_read_context.take() {
            Some(context) => revision::run_with_public_read_context(args, context, stdout),
            None => revision::run(args, stdout),
        },
        Command::Store(args) => store::run(args, stdout, stderr),
        Command::Summary(args) => summary::run(args, stdout),
        Command::Validation(args) => match public_read_context.take() {
            Some(context) => validation::run_with_public_read_context(args, context, stdout),
            None => validation::run(args, stdout, stderr),
        },
        Command::Version(args) => version::run(args, stdout),
    };
    for diagnostic in pointbreak::session::take_derived_write_diagnostics() {
        let _ = writeln!(stderr, "advisory: {}", diagnostic.message);
    }
    if result.is_ok() {
        emit_family_link_advisory(
            advisory_repo.as_deref(),
            |repo| pointbreak::session::family_link_advisory(repo),
            stderr,
        );
    }
    result
}

/// The shared CLI write seam: the repository whose write store this invocation
/// resolves, or `None` for a read (or a store verb that works without one).
/// Every verb that lands events through the resolved write store answers here,
/// so write-path signals such as the family-split advisory cover them all
/// without per-command wiring that could drift. Classification only — store
/// resolution and writer targeting stay with each command's library call.
fn write_store_repo(command: &Command) -> Option<&std::path::Path> {
    match command {
        Command::Assessment(args) => args.write_store_repo(),
        Command::Association(args) => args.write_store_repo(),
        Command::Capture(args) => args.write_store_repo(),
        Command::Change(args) => args.write_store_repo(),
        Command::Endorse(args) => args.write_store_repo(),
        Command::Fact(args) => args.write_store_repo(),
        Command::InputRequest(args) => args.write_store_repo(),
        Command::Observation(args) => args.write_store_repo(),
        Command::Store(args) => args.write_store_repo(),
        Command::Validation(args) => args.write_store_repo(),
        Command::Attention(_)
        | Command::Diff(_)
        | Command::History(_)
        | Command::Identity(_)
        | Command::Inspect(_)
        | Command::Key(_)
        | Command::Revision(_)
        | Command::Summary(_)
        | Command::Version(_) => None,
    }
}

/// Best-effort family-split advisory after a successful write (ADR-0033): when
/// the written worktree is splitting off from a family store a sibling worktree
/// is linked to, say so as one stderr line. Never fails the command — a lookup
/// error is swallowed, and a read (`repo == None`) never looks.
fn emit_family_link_advisory(
    repo: Option<&std::path::Path>,
    advise: impl FnOnce(&std::path::Path) -> pointbreak::error::Result<Option<String>>,
    stderr: &mut dyn Write,
) {
    let Some(repo) = repo else { return };
    if let Ok(Some(advisory)) = advise(repo) {
        let _ = writeln!(stderr, "{advisory}");
    }
}

#[cfg(test)]
mod write_seam_tests {
    use std::path::Path;

    use super::*;

    fn seam_repo(argv: &[&str]) -> Option<std::path::PathBuf> {
        let cli = Cli::try_parse_from(argv).unwrap_or_else(|err| panic!("{argv:?}: {err}"));
        write_store_repo(&cli.command).map(Path::to_path_buf)
    }

    #[test]
    fn write_verbs_answer_the_shared_seam_with_their_repo() {
        for argv in [
            vec!["pointbreak", "capture", "--repo", "/w"],
            vec![
                "pointbreak",
                "store",
                "remove",
                "--repo",
                "/w",
                "--unreachable",
            ],
            vec!["pointbreak", "store", "gc", "--repo", "/w"],
            vec!["pointbreak", "store", "compact", "--repo", "/w"],
            vec!["pointbreak", "endorse", "evt:abc", "--repo", "/w"],
        ] {
            assert_eq!(
                seam_repo(&argv).as_deref(),
                Some(Path::new("/w")),
                "{argv:?}"
            );
        }
    }

    #[test]
    fn reads_and_repo_less_store_verbs_stay_off_the_seam() {
        for argv in [
            vec!["pointbreak", "store", "status", "--repo", "/w"],
            vec!["pointbreak", "store", "list"],
            vec!["pointbreak", "store", "forget", "fam"],
            vec!["pointbreak", "observation", "list", "--repo", "/w"],
            vec!["pointbreak", "validation", "list", "--repo", "/w"],
            vec!["pointbreak", "association", "list", "--repo", "/w"],
            vec!["pointbreak", "input-request", "list", "--repo", "/w"],
            vec!["pointbreak", "change", "list", "--repo", "/w"],
            vec!["pointbreak", "diff", "--repo", "/w"],
            vec!["pointbreak", "history", "--repo", "/w"],
            vec!["pointbreak", "version"],
        ] {
            assert_eq!(seam_repo(&argv), None, "{argv:?}");
        }
    }

    #[test]
    fn advisory_is_one_stderr_line_and_never_fails_the_command() {
        let mut stderr = Vec::new();
        emit_family_link_advisory(
            Some(Path::new("/w")),
            |repo| {
                assert_eq!(repo, Path::new("/w"));
                Ok(Some("family store \"fam\" is linked elsewhere".to_owned()))
            },
            &mut stderr,
        );
        assert_eq!(
            String::from_utf8(stderr).unwrap(),
            "family store \"fam\" is linked elsewhere\n"
        );

        // No advisory, a lookup error, or a read: nothing on stderr.
        let mut stderr = Vec::new();
        emit_family_link_advisory(Some(Path::new("/w")), |_| Ok(None), &mut stderr);
        emit_family_link_advisory(
            Some(Path::new("/w")),
            |_| {
                Err(pointbreak::error::ShoreError::Message(
                    "unresolvable".to_owned(),
                ))
            },
            &mut stderr,
        );
        emit_family_link_advisory(None, |_| panic!("a read never looks"), &mut stderr);
        assert!(stderr.is_empty());
    }
}

#[cfg(test)]
mod change_reader_cli_tests {
    use super::*;

    #[test]
    fn change_reader_commands_are_a_distinct_cold_cli_family() {
        for args in [
            vec!["pointbreak", "change", "profile"],
            vec!["pointbreak", "change", "list"],
            vec!["pointbreak", "change", "show", "change:sha256:one"],
            vec!["pointbreak", "change", "select", "change:sha256:one"],
            vec![
                "pointbreak",
                "change",
                "revision",
                "change:sha256:one",
                "rev:sha256:one",
                "--artifact-hash",
                "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ],
        ] {
            Cli::try_parse_from(args).expect("Change-capable command parses");
        }
    }

    #[test]
    fn cold_change_read_on_l0_emits_only_the_typed_migration_document() {
        let repo = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success()
        );
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let exit = run_with_io(
            [
                "pointbreak",
                "change",
                "list",
                "--repo",
                repo.path().to_str().unwrap(),
                "--format",
                "json",
            ],
            &mut stdout,
            &mut stderr,
        );
        assert_eq!(
            exit,
            ExitCode::SUCCESS,
            "{}",
            String::from_utf8_lossy(&stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(value["schema"], "pointbreak.store-migration-required");
        assert_eq!(value["state"], "migration_required");
        assert_eq!(stdout.iter().filter(|byte| **byte == b'\n').count(), 1);
    }

    #[test]
    fn exact_review_command_refuses_l0_without_mutation() {
        let repo = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args(["config", "user.name", "Pointbreak Test"])
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args(["config", "user.email", "pointbreak@example.test"])
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args(["config", "commit.gpgsign", "false"])
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(repo.path().join("sample.txt"), "base\n").unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["add", "sample.txt"])
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args(["commit", "--quiet", "-m", "base"])
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(repo.path().join("sample.txt"), "changed\n").unwrap();
        let before = pointbreak::session::store_capability_for_repo(repo.path())
            .unwrap()
            .cursor;
        let revision = format!("rev:sha256:{}", "1".repeat(64));
        let args = vec![
            "pointbreak".to_owned(),
            "observation".to_owned(),
            "list".to_owned(),
            "--repo".to_owned(),
            repo.path().display().to_string(),
            "--exact-revision".to_owned(),
            revision,
        ];
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        assert_eq!(
            run_with_io(args, &mut stdout, &mut stderr),
            ExitCode::FAILURE
        );
        assert!(stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&stderr).contains("migration_required"),
            "{}",
            String::from_utf8_lossy(&stderr)
        );
        let after = pointbreak::session::store_capability_for_repo(repo.path())
            .unwrap()
            .cursor;
        assert_eq!(before, after);
    }

    #[cfg(feature = "longitudinal-counting")]
    #[test]
    fn diagnostic_h1_preserves_the_l0_refusal_and_attributes_only_the_real_preflight() {
        use pointbreak::bench_support::longitudinal::{
            InteractionActorV1, LongitudinalCountingScopeV1, LongitudinalDerivedAccessPhaseV1,
        };

        let repo = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success()
        );
        let revision = format!("rev:sha256:{}", "1".repeat(64));
        let raw_args = vec![
            OsString::from("pointbreak"),
            OsString::from("observation"),
            OsString::from("list"),
            OsString::from("--repo"),
            repo.path().as_os_str().to_owned(),
            OsString::from("--exact-revision"),
            OsString::from(revision),
            OsString::from("--format"),
            OsString::from("json"),
        ];
        let ordinary = Cli::try_parse_from(raw_args.clone()).unwrap();
        let ordinary_error = preflight_public_store_capability(&ordinary, &raw_args)
            .err()
            .expect("L0 refusal")
            .to_string();
        let diagnostic = Cli::try_parse_from(raw_args.clone()).unwrap();
        let counting = LongitudinalCountingScopeV1::new("7".repeat(64)).unwrap();
        counting.record_execution_actor_once(InteractionActorV1::RequestReader);
        let _guard = counting.enter();

        let diagnostic_error = preflight_public_store_capability(&diagnostic, &raw_args)
            .err()
            .expect("same L0 refusal")
            .to_string();

        assert_eq!(diagnostic_error, ordinary_error);
        assert_eq!(
            counting
                .snapshot()
                .derived_access_phases
                .iter()
                .map(|sample| sample.phase)
                .collect::<Vec<_>>(),
            vec![LongitudinalDerivedAccessPhaseV1::CliCapabilityPreflightH1]
        );
    }

    #[cfg(feature = "longitudinal-counting")]
    #[test]
    fn qualified_attention_l0_refuses_without_entering_legacy_h1() {
        use pointbreak::bench_support::longitudinal::{
            InteractionActorV1, LongitudinalCountingScopeV1,
        };

        let repo = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success()
        );
        let raw_args = vec![
            OsString::from("pointbreak"),
            OsString::from("attention"),
            OsString::from("list"),
            OsString::from("--repo"),
            repo.path().as_os_str().to_owned(),
            OsString::from("--revision"),
            OsString::from(format!("rev:sha256:{}", "1".repeat(64))),
            OsString::from("--format"),
            OsString::from("json"),
        ];
        let cli = Cli::try_parse_from(raw_args.clone()).unwrap();
        let counting = LongitudinalCountingScopeV1::new("8".repeat(64)).unwrap();
        counting.record_execution_actor_once(InteractionActorV1::RequestReader);
        let _guard = counting.enter();

        let error = preflight_public_store_capability(&cli, &raw_args)
            .err()
            .expect("L0 refusal")
            .to_string();

        assert!(error.contains("migration_required"), "{error}");
        let snapshot = counting.snapshot();
        assert!(snapshot.derived_access_phases.is_empty());
        assert_eq!(snapshot.counters.directory_entries_walked, 0);
        assert_eq!(snapshot.counters.event_decodes, 0);
    }

    #[cfg(feature = "longitudinal-counting")]
    #[test]
    fn qualified_revision_show_l0_refuses_without_entering_legacy_h1() {
        use pointbreak::bench_support::longitudinal::{
            InteractionActorV1, LongitudinalCountingScopeV1,
        };

        let repo = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success()
        );
        let raw_args = vec![
            OsString::from("pointbreak"),
            OsString::from("revision"),
            OsString::from("show"),
            OsString::from(format!("rev:sha256:{}", "1".repeat(64))),
            OsString::from("--repo"),
            repo.path().as_os_str().to_owned(),
            OsString::from("--format"),
            OsString::from("json"),
        ];
        let cli = Cli::try_parse_from(raw_args.clone()).unwrap();
        let counting = LongitudinalCountingScopeV1::new("6".repeat(64)).unwrap();
        counting.record_execution_actor_once(InteractionActorV1::RequestReader);
        let _guard = counting.enter();

        let error = preflight_public_store_capability(&cli, &raw_args)
            .err()
            .expect("L0 refusal")
            .to_string();

        assert!(error.contains("migration_required"), "{error}");
        let snapshot = counting.snapshot();
        assert!(
            snapshot.derived_access_phases.is_empty(),
            "qualified revision show must not enter the legacy H1 preflight phase: {:?}",
            snapshot
                .derived_access_phases
                .iter()
                .map(|sample| sample.phase)
                .collect::<Vec<_>>()
        );
        assert_eq!(snapshot.counters.directory_entries_walked, 0);
        assert_eq!(snapshot.counters.event_decodes, 0);
    }

    #[test]
    fn legacy_preflight_arm_delegates_to_the_admission_table() {
        // Whitespace- and qualification-tolerant: rustfmt may break the call across lines.
        const CLI_SOURCE: &str = include_str!("mod.rs");
        let start = CLI_SOURCE
            .find("fn preflight_public_store_capability(")
            .expect("preflight start");
        let end = CLI_SOURCE[start..]
            .find("#[cfg(test)]\nmod invocation_read_catalog_tests")
            .expect("preflight end");
        let preflight = &CLI_SOURCE[start..start + end];
        assert!(preflight.contains("legacy_admission_v1("));
        assert!(preflight.contains("LegacyAdmissionSurfaceV1::PublicCliCommand"));
        assert!(
            !preflight.contains("StoreCapabilityStatus::Ready"),
            "the arm must not re-decide the table"
        );
        assert!(!preflight.contains("StoreCapabilityStatus::MigrationInProgress"));
    }

    #[test]
    fn untouched_l0_history_refuses_with_the_migration_required_string() {
        let repo = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success()
        );
        let raw_args = vec![
            OsString::from("pointbreak"),
            OsString::from("history"),
            OsString::from("--repo"),
            repo.path().as_os_str().to_owned(),
            OsString::from("--format"),
            OsString::from("json"),
        ];
        let cli = Cli::try_parse_from(raw_args.clone()).unwrap();
        let error = preflight_public_store_capability(&cli, &raw_args)
            .err()
            .expect("L0 refusal")
            .to_string();
        assert_eq!(
            error,
            "migration_required; this command requires an explicit completed store migration"
        );
    }

    #[test]
    fn bounded_derived_reads_keep_the_l0_refusal_through_the_bounded_probe() {
        let repo = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success()
        );
        for arguments in [
            &["history", "--limit", "1"][..],
            &["attention", "list"][..],
            &["revision", "list", "--limit", "1"][..],
        ] {
            let mut raw_args = vec![OsString::from("pointbreak")];
            raw_args.extend(arguments.iter().map(OsString::from));
            raw_args.push(OsString::from("--repo"));
            raw_args.push(repo.path().as_os_str().to_owned());
            let cli = Cli::try_parse_from(raw_args.clone()).unwrap();
            assert_eq!(
                classify_invocation_read_v1(&cli),
                InvocationReadCatalogV1::LegacyPreflight(LegacyPreflightKindV1::BoundedDerivedRead),
                "{arguments:?}",
            );
            let error = preflight_public_store_capability(&cli, &raw_args)
                .err()
                .expect("L0 refusal")
                .to_string();
            assert_eq!(
                error,
                "migration_required; this command requires an explicit completed store migration",
                "{arguments:?}",
            );
        }
    }
}

#[cfg(all(test, feature = "longitudinal-counting"))]
mod longitudinal_counting_tests {
    use std::io::{Error, ErrorKind};

    use sha2::{Digest, Sha256};

    use super::*;

    fn legacy_context() -> serde_json::Value {
        serde_json::json!({
            "rootIdentity": "2".repeat(64),
            "operation": "VERSION",
            "phase": "cold",
            "baseExecutionIdentitySha256": "3".repeat(64),
            "derivativeExecutionIdentitySha256": "4".repeat(64),
            "manifestSha256": "5".repeat(64),
            "scheduleSha256": "6".repeat(64),
            "success": false,
            "semanticResultSha256": "7".repeat(64),
            "includeCapacityOwnership": false
        })
    }

    fn interaction_request(receipt_path: &std::path::Path) -> serde_json::Value {
        serde_json::json!({
            "runIdentity": "1".repeat(64),
            "context": legacy_context(),
            "interactionContext": {
                "execution": {
                    "sourceCommit": "a".repeat(40),
                    "sourceTree": "b".repeat(40),
                    "cargoLockSha256": "c".repeat(64),
                    "binaryPath": "/tmp/pointbreak-interaction-test",
                    "binarySha256": "d".repeat(64),
                    "buildProfile": "debug",
                    "rustcVersion": "rustc test",
                    "features": ["gix", "longitudinal-counting"]
                },
                "route": "version_json",
                "arguments": ["version", "--format", "json"],
                "setupExpectation": "not_applicable"
            },
            "receiptPath": receipt_path
        })
    }

    fn sha256(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    struct PartialThenErrorWriter {
        accepted: Vec<u8>,
        writes: usize,
    }

    impl Write for PartialThenErrorWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.writes += 1;
            if self.writes == 1 {
                let accepted = bytes.len().min(3);
                self.accepted.extend_from_slice(&bytes[..accepted]);
                Ok(accepted)
            } else {
                Err(Error::new(
                    ErrorKind::BrokenPipe,
                    "fixture writer rejected bytes",
                ))
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn final_cli_writer_counts_only_successfully_emitted_stdout_bytes() {
        let scope = pointbreak::bench_support::longitudinal::LongitudinalCountingScopeV1::new(
            "9".repeat(64),
        )
        .expect("valid scope");
        let _guard = scope.enter();
        let mut output = Vec::new();
        let mut writer = LongitudinalCountingWriter::new(&mut output);

        writer.write_all(b"pointbreak").expect("write output");
        writer.flush().expect("flush output");

        assert_eq!(output, b"pointbreak");
        assert_eq!(
            scope.snapshot().counters.response_bytes,
            b"pointbreak".len() as u64
        );
    }

    #[test]
    fn counted_writer_hashes_only_each_accepted_prefix_and_preserves_errors() {
        let scope = pointbreak::bench_support::longitudinal::LongitudinalCountingScopeV1::new(
            "8".repeat(64),
        )
        .expect("valid scope");
        let _guard = scope.enter();
        let mut output = PartialThenErrorWriter {
            accepted: Vec::new(),
            writes: 0,
        };
        let mut writer = LongitudinalCountingWriter::new(&mut output);

        assert_eq!(writer.write(b"abcdef").expect("partial write"), 3);
        let error = writer.write(b"def").expect_err("writer error");
        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
        assert_eq!(error.to_string(), "fixture writer rejected bytes");
        assert_eq!(writer.semantic_result_sha256(), sha256(b"abc"));
        assert_eq!(scope.snapshot().counters.response_bytes, 3);
        assert_eq!(output.accepted, b"abc");
    }

    #[test]
    fn interaction_transport_binds_actual_route_actor_outcome_and_accepted_stdout() {
        let directory = tempfile::tempdir().expect("temporary receipt directory");
        let receipt_path = directory.path().join("interaction-receipt.json");
        let request = interaction_request(&receipt_path);
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&request).expect("request JSON"));
        let raw_args = vec![
            OsString::from("pointbreak"),
            OsString::from("--longitudinal-counting"),
            OsString::from(&encoded),
            OsString::from("version"),
            OsString::from("--format"),
            OsString::from("json"),
        ];
        let mut cli = Cli::try_parse_from(raw_args.clone()).expect("valid CLI");
        assert_eq!(
            cli.longitudinal_counting.take().as_deref(),
            Some(encoded.as_str())
        );
        let product_stdout = b"{\"ok\":true}\n";
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let exit = run_counted_cli_with_dispatch(
            cli,
            &mut stdout,
            &mut stderr,
            &encoded,
            &raw_args,
            |_, stdout, _, _| {
                pointbreak::bench_support::longitudinal::LongitudinalCountingScopeV1::current()
                    .expect("active interaction scope")
                    .record_observed_route_state_once(
                        pointbreak::bench_support::longitudinal::InteractionObservedRouteStateV1::NotApplicable,
                    );
                stdout.write_all(product_stdout)?;
                Ok(())
            },
        );

        assert_eq!(
            exit,
            ExitCode::SUCCESS,
            "{}",
            String::from_utf8_lossy(&stderr)
        );
        assert_eq!(stdout, product_stdout);
        let receipt: pointbreak::bench_support::longitudinal::InteractionPerformanceReceiptV1 =
            serde_json::from_slice(&std::fs::read(&receipt_path).expect("receipt bytes"))
                .expect("receipt JSON");
        receipt.validate().expect("valid interaction receipt");
        assert_eq!(
            receipt.observed.route,
            pointbreak::bench_support::longitudinal::InteractionRouteV1::VersionJson
        );
        assert_eq!(
            receipt.observed.execution_actor,
            pointbreak::bench_support::longitudinal::InteractionActorV1::RequestReader
        );
        assert!(receipt.observed.success);
        assert_eq!(receipt.observed.exit_code, 0);
        assert_eq!(
            receipt.observed.semantic_result_sha256,
            sha256(product_stdout)
        );
    }

    #[test]
    fn interaction_transport_rejects_expected_arguments_that_do_not_match_actual_argv() {
        let directory = tempfile::tempdir().expect("temporary receipt directory");
        let receipt_path = directory.path().join("interaction-receipt.json");
        let mut request = interaction_request(&receipt_path);
        request["interactionContext"]["arguments"] = serde_json::json!(["version"]);
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&request).expect("request JSON"));
        let raw_args = vec![
            OsString::from("pointbreak"),
            OsString::from("--longitudinal-counting"),
            OsString::from(&encoded),
            OsString::from("version"),
            OsString::from("--format"),
            OsString::from("json"),
        ];
        let mut cli = Cli::try_parse_from(raw_args.clone()).expect("valid CLI");
        cli.longitudinal_counting.take();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let exit = run_counted_cli_with_dispatch(
            cli,
            &mut stdout,
            &mut stderr,
            &encoded,
            &raw_args,
            |_, _, _, _| panic!("mismatched route must fail before product dispatch"),
        );

        assert_eq!(exit, ExitCode::FAILURE);
        assert!(stdout.is_empty());
        assert!(!receipt_path.exists());
        assert!(String::from_utf8_lossy(&stderr).contains("arguments do not match"));
    }

    #[test]
    fn interaction_transport_rejects_an_expected_route_that_does_not_match_actual_argv() {
        let directory = tempfile::tempdir().expect("temporary receipt directory");
        let receipt_path = directory.path().join("interaction-receipt.json");
        let mut request = interaction_request(&receipt_path);
        request["interactionContext"]["route"] = serde_json::json!("assessment_current_result");
        request["interactionContext"]["setupExpectation"] =
            serde_json::json!("authoritative_replay");
        request["interactionContext"]["fixtureIdentitySha256"] = serde_json::json!("e".repeat(64));
        request["interactionContext"]["revision"] =
            serde_json::json!(format!("rev:sha256:{}", "f".repeat(64)));
        request["interactionContext"]["track"] = serde_json::json!("agent:reviewer");
        request["interactionContext"]["domainActor"] = serde_json::json!("actor:agent:test");
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&request).expect("request JSON"));
        let raw_args = vec![
            OsString::from("pointbreak"),
            OsString::from("--longitudinal-counting"),
            OsString::from(&encoded),
            OsString::from("version"),
            OsString::from("--format"),
            OsString::from("json"),
        ];
        let mut cli = Cli::try_parse_from(raw_args.clone()).expect("valid CLI");
        cli.longitudinal_counting.take();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let exit = run_counted_cli_with_dispatch(
            cli,
            &mut stdout,
            &mut stderr,
            &encoded,
            &raw_args,
            |_, _, _, _| panic!("mismatched route must fail before product dispatch"),
        );

        assert_eq!(exit, ExitCode::FAILURE);
        assert!(stdout.is_empty());
        assert!(!receipt_path.exists());
        assert!(String::from_utf8_lossy(&stderr).contains("route does not match"));
    }

    #[test]
    fn interaction_transport_rejects_caller_supplied_observed_facts() {
        let directory = tempfile::tempdir().expect("temporary receipt directory");
        let receipt_path = directory.path().join("interaction-receipt.json");
        let mut request = interaction_request(&receipt_path);
        request["interactionContext"]["observed"] = serde_json::json!({
            "success": true,
            "semanticResultSha256": "0".repeat(64)
        });
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&request).expect("request JSON"));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let exit = run_with_io(
            [
                "pointbreak",
                "--longitudinal-counting",
                encoded.as_str(),
                "version",
                "--format",
                "json",
            ],
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(exit, ExitCode::FAILURE);
        assert!(stdout.is_empty());
        assert!(!receipt_path.exists());
        assert!(String::from_utf8_lossy(&stderr).contains("unknown field"));
    }

    #[test]
    fn interaction_transport_refuses_a_preexisting_receipt_before_dispatch() {
        let directory = tempfile::tempdir().expect("temporary receipt directory");
        let receipt_path = directory.path().join("interaction-receipt.json");
        std::fs::write(&receipt_path, b"preserve me\n").expect("preexisting receipt");
        let request = interaction_request(&receipt_path);
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&request).expect("request JSON"));
        let raw_args = vec![
            OsString::from("pointbreak"),
            OsString::from("--longitudinal-counting"),
            OsString::from(&encoded),
            OsString::from("version"),
            OsString::from("--format"),
            OsString::from("json"),
        ];
        let mut cli = Cli::try_parse_from(raw_args.clone()).expect("valid CLI");
        cli.longitudinal_counting.take();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let exit = run_counted_cli_with_dispatch(
            cli,
            &mut stdout,
            &mut stderr,
            &encoded,
            &raw_args,
            |_, _, _, _| panic!("preexisting path must fail before product dispatch"),
        );

        assert_eq!(exit, ExitCode::FAILURE);
        assert!(stdout.is_empty());
        assert_eq!(
            std::fs::read(&receipt_path).expect("preserved receipt"),
            b"preserve me\n"
        );
        assert!(String::from_utf8_lossy(&stderr).contains("already exists"));
    }

    #[test]
    fn interaction_receipt_validation_failure_never_publishes_a_partial_receipt() {
        let directory = tempfile::tempdir().expect("temporary receipt directory");
        let receipt_path = directory.path().join("interaction-receipt.json");
        let request = interaction_request(&receipt_path);
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&request).expect("request JSON"));
        let raw_args = vec![
            OsString::from("pointbreak"),
            OsString::from("--longitudinal-counting"),
            OsString::from(&encoded),
            OsString::from("version"),
            OsString::from("--format"),
            OsString::from("json"),
        ];
        let mut cli = Cli::try_parse_from(raw_args.clone()).expect("valid CLI");
        cli.longitudinal_counting.take();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let exit = run_counted_cli_with_dispatch(
            cli,
            &mut stdout,
            &mut stderr,
            &encoded,
            &raw_args,
            |_, stdout, _, _| {
                stdout.write_all(b"product output\n")?;
                Ok(())
            },
        );

        assert_eq!(exit, ExitCode::FAILURE);
        assert_eq!(stdout, b"product output\n");
        assert!(!receipt_path.exists());
        assert!(String::from_utf8_lossy(&stderr).contains("observed route state"));
    }

    #[test]
    fn interaction_receipt_failure_preserves_the_product_error_first() {
        let directory = tempfile::tempdir().expect("temporary receipt directory");
        let receipt_path = directory.path().join("interaction-receipt.json");
        let request = interaction_request(&receipt_path);
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&request).expect("request JSON"));
        let raw_args = vec![
            OsString::from("pointbreak"),
            OsString::from("--longitudinal-counting"),
            OsString::from(&encoded),
            OsString::from("version"),
            OsString::from("--format"),
            OsString::from("json"),
        ];
        let mut cli = Cli::try_parse_from(raw_args.clone()).expect("valid CLI");
        cli.longitudinal_counting.take();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let exit = run_counted_cli_with_dispatch(
            cli,
            &mut stdout,
            &mut stderr,
            &encoded,
            &raw_args,
            |_, _, _, _| Err("product failed exactly".into()),
        );

        assert_eq!(exit, ExitCode::FAILURE);
        assert!(stdout.is_empty());
        assert!(!receipt_path.exists());
        let stderr = String::from_utf8(stderr).expect("UTF-8 stderr");
        assert!(stderr.starts_with("product failed exactly\n"), "{stderr}");
        assert!(
            stderr.contains("could not write longitudinal counting receipt:"),
            "{stderr}"
        );
    }

    #[test]
    fn interaction_transport_records_the_real_product_error_outcome() {
        let directory = tempfile::tempdir().expect("temporary receipt directory");
        let receipt_path = directory.path().join("interaction-receipt.json");
        let request = interaction_request(&receipt_path);
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&request).expect("request JSON"));
        let raw_args = vec![
            OsString::from("pointbreak"),
            OsString::from("--longitudinal-counting"),
            OsString::from(&encoded),
            OsString::from("version"),
            OsString::from("--format"),
            OsString::from("json"),
        ];
        let mut cli = Cli::try_parse_from(raw_args.clone()).expect("valid CLI");
        cli.longitudinal_counting.take();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let exit = run_counted_cli_with_dispatch(
            cli,
            &mut stdout,
            &mut stderr,
            &encoded,
            &raw_args,
            |_, _, _, _| {
                pointbreak::bench_support::longitudinal::LongitudinalCountingScopeV1::current()
                    .expect("active interaction scope")
                    .record_observed_route_state_once(
                        pointbreak::bench_support::longitudinal::InteractionObservedRouteStateV1::NotApplicable,
                    );
                Err("product failed exactly".into())
            },
        );

        assert_eq!(exit, ExitCode::FAILURE);
        assert!(stdout.is_empty());
        assert!(String::from_utf8_lossy(&stderr).contains("product failed exactly"));
        let receipt: pointbreak::bench_support::longitudinal::InteractionPerformanceReceiptV1 =
            serde_json::from_slice(&std::fs::read(&receipt_path).expect("receipt bytes"))
                .expect("receipt JSON");
        assert!(!receipt.observed.success);
        assert_eq!(receipt.observed.exit_code, 1);
        assert_eq!(receipt.observed.semantic_result_sha256, sha256(b""));
    }

    #[test]
    fn interaction_transport_rejects_a_relative_receipt_path() {
        let mut request = interaction_request(std::path::Path::new("relative-receipt.json"));
        request["receiptPath"] = serde_json::json!("relative-receipt.json");
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&request).expect("request JSON"));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let exit = run_with_io(
            [
                "pointbreak",
                "--longitudinal-counting",
                encoded.as_str(),
                "version",
                "--format",
                "json",
            ],
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(exit, ExitCode::FAILURE);
        assert!(stdout.is_empty());
        assert!(String::from_utf8_lossy(&stderr).contains("must be absolute"));
    }

    #[test]
    fn hidden_cli_transport_writes_a_disjoint_receipt_after_the_final_stdout_boundary() {
        let directory = tempfile::tempdir().expect("temporary receipt directory");
        let receipt_path = directory.path().join("receipt.json");
        let request = serde_json::json!({
            "runIdentity": "1".repeat(64),
            "context": legacy_context(),
            "receiptPath": receipt_path
        });
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&request).expect("request JSON"));
        let raw_args = vec![
            OsString::from("pointbreak"),
            OsString::from("--longitudinal-counting"),
            OsString::from(&encoded),
            OsString::from("version"),
            OsString::from("--format"),
            OsString::from("json"),
        ];
        let mut cli = Cli::try_parse_from(raw_args.clone()).expect("valid CLI");
        cli.longitudinal_counting.take();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let exit = run_counted_cli_with_dispatch(
            cli,
            &mut stdout,
            &mut stderr,
            &encoded,
            &raw_args,
            |cli, stdout, _, _| match cli.command {
                Command::Version(args) => version::run(args, stdout),
                _ => unreachable!("version fixture parsed another command"),
            },
        );

        assert_eq!(
            exit,
            ExitCode::SUCCESS,
            "{}",
            String::from_utf8_lossy(&stderr)
        );
        let receipt: pointbreak::bench_support::longitudinal::LongitudinalCounterReceiptV1 =
            serde_json::from_slice(&std::fs::read(receipt_path).expect("receipt bytes"))
                .expect("receipt JSON");
        assert!(receipt.success);
        assert_eq!(receipt.operation, "VERSION");
        assert_eq!(receipt.counters.response_bytes, stdout.len() as u64);
        assert!(receipt.capacity_ownership.is_none());
    }

    #[test]
    fn ordinary_version_invocations_are_byte_and_outcome_stable_without_a_hidden_request() {
        fn run_ordinary_version() -> (Result<(), String>, Vec<u8>) {
            let cli = Cli::try_parse_from(["pointbreak", "version", "--format", "json"])
                .expect("ordinary version CLI");
            assert!(cli.longitudinal_counting.is_none());
            let mut stdout = Vec::new();
            let result = match cli.command {
                Command::Version(args) => version::run(args, &mut stdout),
                _ => unreachable!("version fixture parsed another command"),
            }
            .map_err(|error| error.to_string());
            (result, stdout)
        }

        let (first_result, first_stdout) = run_ordinary_version();
        let (second_result, second_stdout) = run_ordinary_version();

        assert_eq!(first_result, second_result);
        assert_eq!(first_stdout, second_stdout);
        assert!(first_result.is_ok());
    }
}
