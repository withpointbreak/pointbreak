//! Product history and freshness reads over the derived-access profile.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;

use rusqlite::OptionalExtension;
use rusqlite::types::Value;
use serde::Serialize;

use super::cursor::TruthCursor;
use super::interaction::{
    AUTHORITATIVE_FALLBACK_HINT, REBUILD_RECOVERY_ACTION, claim_unavailable_hint,
};
use super::layout::{
    DerivedStorageDiscovery, DerivedStorageLayout, DerivedStorageNamespace,
    DerivedStorageTransition, NAMESPACE_CONFLICT_DETAIL,
};
use super::lifecycle::{
    AuthorityGap, CurrentGeneration, DerivedAccessLifecycle, LifecycleControl, LifecycleError,
    LifecycleProgress,
};
use super::locator::{LocatorRead, normalize_occurred_at};
use super::product_contract::{DerivedAccessAvailability, DerivedAccessProfile};
pub(super) use super::runtime::DerivedAccessMode as DerivedHistoryMode;
use super::runtime::{
    DerivedAccessMaintenance as DerivedHistoryMaintenance, DerivedAccessRuntime, RuntimeCurrentRead,
};
use super::sqlite::LegacyReadContext;
use super::support::support_event_ids;
use crate::canonical_hash::sha256_json_prefixed;
use crate::session::ProjectionDiagnostic;
use crate::session::derived_access::semantic::state::SemanticStateSnapshot;
use crate::session::event::ShoreEvent;
use crate::session::store::backend::StoreBackend;
use crate::session::store::resolution::{
    activated_store_capability_for_repo, resolve_read_store_with_derived_access_profile,
};
use crate::session::workflow::{
    BaseProjectionConfig, DistinctValues, HistoryCursor, HistoryOrder, HistoryPage, HistoryQuery,
    QueryDiagnostic, ReviewHistoryEntry, history_entries_from_selected_events,
};

const PRODUCT_HISTORY_SCHEMA_V5: &str = "pointbreak.sqlite-derived-access-history.v5";
const PROJECTION_STAMP_SCHEMA_V1: &str = "pointbreak.derived-access-projection-stamp.v1";
const ACTIVE_PROFILE: &str = "sqlite-wal-bodyless-v1";

#[cfg(test)]
pub(crate) fn product_history_stamp_schema() -> &'static str {
    PRODUCT_HISTORY_SCHEMA_V5
}
const REVIEW_EVENT_CTE: &str = "
WITH revision_object_ranked AS (
    SELECT event.revision_id, revision.object_id,
           row_number() OVER (
               PARTITION BY event.revision_id
               ORDER BY locator.normalized_occurred_at DESC, locator.event_id DESC
           ) AS rank
    FROM semantic_revision_fact AS revision
    JOIN semantic_event_fact_text AS event ON event.sequence = revision.sequence
    JOIN locator_event_text AS locator ON locator.sequence = revision.sequence
),
revision_object AS (
    SELECT revision_id, object_id
    FROM revision_object_ranked
    WHERE rank = 1
),
review_event AS (
    SELECT locator.sequence, locator.event_id, locator.normalized_occurred_at,
           locator.event_type, locator.track_id, event.revision_id, event.actor_id,
           revision_object.object_id
    FROM locator_event_text AS locator
    JOIN semantic_event_fact_text AS event ON event.sequence = locator.sequence
    LEFT JOIN revision_object ON revision_object.revision_id = event.revision_id
    WHERE locator.event_type NOT IN (
        'task_checkpoint_captured',
        'task_observation_recorded',
        'event_signature_recorded',
        'artifact_removed',
        'change_declared',
        'change_membership_asserted',
        'change_membership_withdrawn',
        'change_link_asserted',
        'change_revision_relation_asserted',
        'change_revision_relation_withdrawn',
        'revision_relation_attested',
        'review_fact_ported'
    )
      AND (
          event.revision_id IS NOT NULL
          OR locator.event_type NOT IN (
              'work_object_proposed',
              'input_request_opened',
              'input_request_responded'
          )
      )
)";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[doc(hidden)]
pub enum DerivedHistoryAvailability {
    Absent,
    Bootstrapping,
    Current,
    CatchingUp,
    RebuildRequired,
    Quarantined,
    Unavailable,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc(hidden)]
pub struct DerivedHistoryStatus {
    pub availability: DerivedHistoryAvailability,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[doc(hidden)]
pub enum DerivedHistoryProgressPhase {
    CursorPopulation,
    ProjectionPopulation,
    StrictVerification,
    Finalizing,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc(hidden)]
pub struct DerivedHistoryLifecycleStatus {
    pub active: bool,
    pub availability: DerivedHistoryAvailability,
    pub namespace: DerivedHistoryNamespace,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<DerivedHistoryProgressPhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_events: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_events: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_milliseconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta_milliseconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Typed cause of an unavailability that only an operator can clear.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<DerivedHistoryUnavailableReason>,
    pub rebuild_in_flight: bool,
    pub rebuild_paused: bool,
    /// Present only when `availability` is `rebuild_required` because the
    /// authority check proved that truth moved past what the generation
    /// recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authority_gap: Option<DerivedHistoryAuthorityGap>,
    /// Derived write degradation diagnostics this process retained (at most
    /// eight, oldest first). They ride the document envelope, not the body.
    #[serde(skip)]
    pub writer_diagnostics: Vec<ProjectionDiagnostic>,
    #[serde(skip)]
    pub conflict_paths: Option<DerivedHistoryConflictPaths>,
}

impl DerivedHistoryLifecycleStatus {
    /// The document envelope's diagnostics. A `rebuild_required` status always
    /// names the gap, because the write diagnostics are process-local and a
    /// fresh process has none.
    pub fn diagnostics(&self) -> Vec<ProjectionDiagnostic> {
        let gap = (self.availability == DerivedHistoryAvailability::RebuildRequired).then(|| {
            ProjectionDiagnostic {
                code: "derived_access_rebuild_required".to_owned(),
                message: self
                    .detail
                    .clone()
                    .unwrap_or_else(|| REBUILD_RECOVERY_ACTION.to_owned()),
            }
        });
        gap.into_iter()
            .chain(self.writer_diagnostics.iter().cloned())
            .collect()
    }
}

/// Why derived access is unavailable when the cause is typed rather than a
/// message: `journal_unavailable` means the store's NTFS volume has no active
/// change journal. It is not transient, so nothing retries it; `detail` names
/// the volume and both remedies.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[doc(hidden)]
pub enum DerivedHistoryUnavailableReason {
    JournalUnavailable,
}

impl DerivedHistoryUnavailableReason {
    /// The reason exactly as the JSON document spells it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::JournalUnavailable => "journal_unavailable",
        }
    }
}

/// The change check behind a `rebuild_required` verdict.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc(hidden)]
pub struct DerivedHistoryAuthorityGap {
    /// The change-check mechanism that produced the verdict.
    pub mechanism: String,
    /// `changed` or `indeterminate`.
    pub verdict: String,
    /// The derived head the recorded authority was bound to.
    pub recorded_head: DerivedHistoryRecordedHead,
    /// Opaque identity of the authority stamp the generation recorded.
    pub recorded_authority: String,
    /// Opaque identity of the authority stamp the journal shows now.
    pub observed_authority: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc(hidden)]
pub struct DerivedHistoryRecordedHead {
    pub epoch: u64,
    pub sequence: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[doc(hidden)]
pub enum DerivedHistoryNamespace {
    Absent,
    Stable,
    Legacy,
    Conflict,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[doc(hidden)]
pub struct DerivedHistoryConflictPaths {
    pub stable: PathBuf,
    pub legacy: PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[doc(hidden)]
pub enum DerivedHistoryTransition {
    NotNeeded,
    Deferred,
    Moved,
    Conflict,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc(hidden)]
pub enum DerivedHistoryControl {
    Continue,
    Cancel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc(hidden)]
pub struct DerivedHistoryProgress {
    pub phase: DerivedHistoryProgressPhase,
    pub completed_events: usize,
    pub total_events: usize,
    pub completed_bytes: u64,
    pub elapsed_milliseconds: u64,
    pub eta_milliseconds: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[doc(hidden)]
pub struct DerivedHistoryLifecycleReceipt {
    pub availability: DerivedHistoryAvailability,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_sequence: Option<u64>,
    pub rebuilt: bool,
    pub transition: DerivedHistoryTransition,
    pub moved_artifact_count: usize,
    pub reclaimed_generation_count: usize,
    pub retained_reader_generation_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Read boundaries inside the legacy history and new-count routes where an
/// authoritative write can land between two derived reads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::session) enum LegacyHistoryReadBoundary {
    ContextRead,
    CheckpointRead,
}

#[doc(hidden)]
pub enum DerivedHistoryRoute<T> {
    Off,
    Ready(T),
    ExhaustiveSearchFallback,
    Unavailable(DerivedHistoryStatus),
}

#[derive(Clone, Debug)]
#[doc(hidden)]
pub struct DerivedHistoryPage {
    pub projection_stamp: String,
    pub event_count: usize,
    pub entries: Vec<ReviewHistoryEntry>,
    pub facets: BTreeMap<String, usize>,
    pub match_count: usize,
    pub offset: usize,
    pub match_index: Option<usize>,
    pub diagnostics: Vec<ProjectionDiagnostic>,
    pub query_notices: Vec<QueryDiagnostic>,
    pub distinct_values: DistinctValues,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[doc(hidden)]
pub struct DerivedHistoryNewCount {
    pub projection_stamp: String,
    pub new_count: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[doc(hidden)]
pub struct DerivedHistoryFreshness {
    pub projection_stamp: String,
    pub event_count: u64,
}

#[doc(hidden)]
pub struct DerivedHistoryAccess {
    runtime: Arc<DerivedAccessRuntime>,
}

impl DerivedHistoryAccess {
    pub(super) fn from_mode(mode: DerivedHistoryMode) -> Self {
        Self {
            runtime: DerivedAccessRuntime::from_mode(mode),
        }
    }

    pub(crate) fn from_runtime(runtime: Arc<DerivedAccessRuntime>) -> Self {
        Self { runtime }
    }

    pub(super) fn active_context(&self) -> Option<(&str, &StoreBackend)> {
        self.runtime.active_context()
    }

    pub(super) fn lifecycle(&self) -> Option<&DerivedAccessLifecycle> {
        self.runtime.lifecycle()
    }

    fn rebuild_in_flight(&self) -> bool {
        self.runtime.rebuild_in_flight()
    }

    #[cfg(test)]
    fn maintenance_in_flight(&self) -> bool {
        self.runtime.maintenance_in_flight()
    }

    fn rebuild_paused(&self) -> bool {
        self.runtime.rebuild_paused()
    }

    #[cfg(test)]
    fn rebuild_worker_joined(&self) -> bool {
        self.runtime.rebuild_worker_joined()
    }

    #[cfg(test)]
    pub(in crate::session::derived_access) fn pause_background_worker_for_test(&self) {
        self.runtime.pause_background_worker_for_test();
    }

    pub fn resolve(repo: impl AsRef<Path>) -> Result<Self, String> {
        let profile =
            DerivedAccessProfile::from_environment().map_err(|error| error.to_string())?;
        Self::resolve_with_profile(repo.as_ref(), profile)
    }

    pub(crate) fn from_public_read_store(
        read_store: crate::session::store::resolution::ReadStore,
    ) -> Result<Self, String> {
        Ok(Self::from_runtime(DerivedAccessRuntime::from_read_store(
            read_store,
        )?))
    }

    fn resolve_with_profile(repo: &Path, profile: DerivedAccessProfile) -> Result<Self, String> {
        if profile == DerivedAccessProfile::Off {
            return Ok(Self::from_mode(DerivedHistoryMode::Off));
        }
        let read_store = resolve_read_store_with_derived_access_profile(repo, profile)
            .map_err(|error| error.to_string())?;
        Ok(Self::from_runtime(DerivedAccessRuntime::from_read_store(
            read_store,
        )?))
    }

    /// Resolve the legacy derived-history service for a mixed-cohort Inspector.
    ///
    /// Once a Change/Revision capability activation exists, legacy aggregate
    /// routes are unavailable by contract and the Inspector gates them before
    /// dispatch. Keeping this service explicitly off prevents its event-only
    /// bootstrap from blocking the Change-capable server or mutating a stale
    /// pre-activation sidecar. The Change reader retains its own complete,
    /// capability-validated authority path. An explicit off profile retains
    /// highest precedence and returns before repository capability discovery.
    #[doc(hidden)]
    pub fn resolve_for_inspector(repo: impl AsRef<Path>) -> Result<Self, String> {
        let profile =
            DerivedAccessProfile::from_environment().map_err(|error| error.to_string())?;
        Self::resolve_for_inspector_with_profile(repo.as_ref(), profile)
    }

    fn resolve_for_inspector_with_profile(
        repo: &Path,
        profile: DerivedAccessProfile,
    ) -> Result<Self, String> {
        if profile == DerivedAccessProfile::Off {
            return Ok(Self::from_mode(DerivedHistoryMode::Off));
        }
        if activated_store_capability_for_repo(repo)
            .map_err(|error| error.to_string())?
            .is_some()
        {
            return Ok(Self::from_mode(DerivedHistoryMode::Off));
        }
        Self::resolve_with_profile(repo, profile)
    }

    pub fn is_active(&self) -> bool {
        self.runtime.is_active()
    }

    /// Claim the shared process-local fallback hint for this exact store.
    ///
    /// Returning `None` means this access is explicitly off or another read or
    /// write already surfaced the same recovery action for this store.
    #[doc(hidden)]
    pub fn claim_authoritative_fallback_hint(&self) -> Option<&'static str> {
        let store_root = &self.runtime.maintenance()?.store_root;
        claim_unavailable_hint(store_root).then_some(AUTHORITATIVE_FALLBACK_HINT)
    }

    /// Report lifecycle progress without requiring a current generation.
    ///
    /// This is the Inspector's recovery-plane read: it never opens a derived
    /// generation and remains available while a first or replacement build is
    /// staging. The normal data routes still decide independently whether a
    /// validated old generation can be served.
    ///
    /// When the most recent background run gave up and nothing is recovering
    /// now, `detail` also says why it stopped.
    #[doc(hidden)]
    pub fn lifecycle_status(&self) -> DerivedHistoryLifecycleStatus {
        let mut status = self.observed_lifecycle_status();
        // Consult the record on every observation: seeing a later publication
        // state, Current included, retires a reason that no longer applies.
        let failure = self.runtime.background_last_failure();
        // Probe the journal at most once per observation, and only when a
        // reason may be reported.
        let live_journal = std::cell::OnceCell::new();
        let journal_probe = || live_journal.get_or_init(|| self.authority_journal_probe());
        // A recorded journal failure holds until the journal is proven active.
        // Once an administrator creates one, the stale record is retired;
        // availability stays fail-closed until a generation is proven. A probe
        // that fails or is skipped proves nothing, so the record stands.
        let failure = failure.filter(|failure| {
            if failure.journal_unavailable.is_none()
                || !matches!(journal_probe(), JournalProbe::Active)
            {
                return true;
            }
            self.runtime.retire_background_journal_failure();
            false
        });
        if status.availability != DerivedHistoryAvailability::Current
            && !status.rebuild_in_flight
            && let Some(failure) = failure
        {
            status.detail = Some(match status.detail.take() {
                Some(detail) => {
                    format!("{detail}; background recovery stopped: {}", failure.detail)
                }
                None => format!("background recovery stopped: {}", failure.detail),
            });
            if failure.journal_unavailable.is_some() {
                status.reason = Some(DerivedHistoryUnavailableReason::JournalUnavailable);
            }
        }
        // Without a usable generation, a process that has not run the worker
        // still names the one cause only an administrator can clear.
        if status.reason.is_none()
            && status.active
            && !status.rebuild_in_flight
            && matches!(
                status.availability,
                DerivedHistoryAvailability::Absent | DerivedHistoryAvailability::RebuildRequired
            )
            && let JournalProbe::Unavailable(unavailable) = journal_probe()
        {
            status.detail = Some(match status.detail.take() {
                Some(detail) => format!("{detail}; {unavailable}"),
                None => unavailable.to_string(),
            });
            status.reason = Some(DerivedHistoryUnavailableReason::JournalUnavailable);
        }
        // No generation can be built or proven while the reason holds.
        if status.reason.is_some()
            && matches!(
                status.availability,
                DerivedHistoryAvailability::Absent | DerivedHistoryAvailability::RebuildRequired
            )
        {
            status.availability = DerivedHistoryAvailability::Unavailable;
        }
        if status.availability == DerivedHistoryAvailability::RebuildRequired {
            status.detail = Some(match status.detail.take() {
                Some(detail) => format!("{detail}; {REBUILD_RECOVERY_ACTION}"),
                None => REBUILD_RECOVERY_ACTION.to_owned(),
            });
        }
        if status.availability != DerivedHistoryAvailability::Current {
            status.writer_diagnostics = super::writer::peek_process_diagnostics()
                .into_iter()
                .map(ProjectionDiagnostic::from)
                .collect();
        }
        status
    }

    /// Read-only probe of the store's authoritative change journal. Only an
    /// NTFS volume can lack one, so elsewhere this proves nothing.
    fn authority_journal_probe(&self) -> JournalProbe {
        let store_root = match (self.runtime.lifecycle(), self.runtime.maintenance()) {
            (Some(lifecycle), _) => lifecycle.store_root().to_path_buf(),
            (None, Some(maintenance)) => maintenance.store_root.clone(),
            (None, None) => return JournalProbe::Inconclusive,
        };
        #[cfg(test)]
        if let Some(probe) =
            crate::session::derived_access::authority_check_override::take_queued_status_probe(
                &store_root,
            )
        {
            return probe;
        }
        #[cfg(windows)]
        {
            JournalProbe::from_change_stamp(
                crate::session::derived_access::QualificationLocalJournal::new(store_root)
                    .change_stamp(),
            )
        }
        #[cfg(not(windows))]
        {
            let _ = store_root;
            JournalProbe::Inconclusive
        }
    }

    fn observed_lifecycle_status(&self) -> DerivedHistoryLifecycleStatus {
        if let Some(maintenance) = self.runtime.maintenance() {
            return maintenance.status_read_only(self.rebuild_in_flight(), self.rebuild_paused());
        }
        let Some(lifecycle) = self.runtime.lifecycle() else {
            return DerivedHistoryLifecycleStatus {
                active: false,
                availability: DerivedHistoryAvailability::Absent,
                namespace: DerivedHistoryNamespace::Absent,
                generation_id: None,
                phase: None,
                completed_events: None,
                total_events: None,
                completed_bytes: None,
                elapsed_milliseconds: None,
                eta_milliseconds: None,
                detail: Some("derived access is disabled".to_owned()),
                reason: None,
                rebuild_in_flight: false,
                rebuild_paused: false,
                authority_gap: None,
                writer_diagnostics: Vec::new(),
                conflict_paths: None,
            };
        };
        match lifecycle.status_read_only() {
            Ok(observed) => DerivedHistoryLifecycleStatus {
                active: true,
                availability: map_availability(observed.availability),
                namespace: namespace_for_layout(lifecycle.paths()),
                generation_id: observed.generation_id,
                phase: observed.phase.map(map_progress_phase),
                completed_events: observed.completed,
                total_events: observed.total,
                completed_bytes: observed.bytes_processed,
                elapsed_milliseconds: observed.elapsed_ms,
                eta_milliseconds: observed.estimated_remaining_ms,
                detail: observed.detail,
                reason: observed
                    .journal_unavailable
                    .as_ref()
                    .map(|_| DerivedHistoryUnavailableReason::JournalUnavailable),
                rebuild_in_flight: self.rebuild_in_flight(),
                rebuild_paused: self.rebuild_paused(),
                authority_gap: observed.authority_gap.map(map_authority_gap),
                writer_diagnostics: Vec::new(),
                conflict_paths: None,
            },
            Err(error) => DerivedHistoryLifecycleStatus {
                active: true,
                availability: DerivedHistoryAvailability::Unavailable,
                namespace: namespace_for_layout(lifecycle.paths()),
                generation_id: None,
                phase: None,
                completed_events: None,
                total_events: None,
                completed_bytes: None,
                elapsed_milliseconds: None,
                eta_milliseconds: None,
                reason: matches!(error, LifecycleError::JournalUnavailable(_))
                    .then_some(DerivedHistoryUnavailableReason::JournalUnavailable),
                detail: Some(error.to_string()),
                rebuild_in_flight: self.rebuild_in_flight(),
                rebuild_paused: self.rebuild_paused(),
                authority_gap: None,
                writer_diagnostics: Vec::new(),
                conflict_paths: None,
            },
        }
    }

    /// Build a missing or unusable generation synchronously. A current
    /// generation is returned unchanged.
    #[doc(hidden)]
    pub fn build(
        &self,
        progress: impl FnMut(DerivedHistoryProgress) -> DerivedHistoryControl,
    ) -> Result<DerivedHistoryLifecycleReceipt, String> {
        self.run_lifecycle(false, progress)
    }

    /// Publish a replacement generation synchronously while preserving any
    /// previously valid generation until completion.
    #[doc(hidden)]
    pub fn rebuild(
        &self,
        progress: impl FnMut(DerivedHistoryProgress) -> DerivedHistoryControl,
    ) -> Result<DerivedHistoryLifecycleReceipt, String> {
        self.run_lifecycle(true, progress)
    }

    fn run_lifecycle(
        &self,
        force: bool,
        mut progress: impl FnMut(DerivedHistoryProgress) -> DerivedHistoryControl,
    ) -> Result<DerivedHistoryLifecycleReceipt, String> {
        let maintenance = self
            .runtime
            .maintenance()
            .ok_or_else(|| "derived-access lifecycle is disabled".to_owned())?;
        if maintenance.profile == DerivedAccessProfile::Off {
            return Err("derived-access lifecycle is disabled".to_owned());
        }
        let transition = DerivedStorageLayout::transition_legacy(&maintenance.store_root)
            .map_err(|error| error.to_string())?;
        let mapped_transition = map_transition(transition.disposition);
        if matches!(
            transition.disposition,
            DerivedStorageTransition::Deferred | DerivedStorageTransition::Conflict
        ) {
            let status = maintenance.status_read_only(false, false);
            return Ok(DerivedHistoryLifecycleReceipt {
                availability: status.availability,
                generation_id: status.generation_id,
                head_sequence: None,
                rebuilt: false,
                transition: mapped_transition,
                moved_artifact_count: 0,
                reclaimed_generation_count: 0,
                retained_reader_generation_count: 0,
                detail: status.detail,
            });
        }

        // The transition may have changed the selected namespace. Construct a
        // fresh lifecycle only after it releases both namespace lock sets.
        let lifecycle = maintenance.lifecycle()?;
        if !force {
            let status = lifecycle.status().map_err(|error| error.to_string())?;
            if status.availability == DerivedAccessAvailability::Current {
                let head_sequence = lifecycle
                    .open_current()
                    .map_err(|error| error.to_string())?
                    .and_then(|current| current.service().locator_checkpoint().ok())
                    .map(|cursor| cursor.sequence);
                self.runtime.clear_background_failure();
                return Ok(DerivedHistoryLifecycleReceipt {
                    availability: DerivedHistoryAvailability::Current,
                    generation_id: status.generation_id,
                    head_sequence,
                    rebuilt: false,
                    transition: mapped_transition,
                    moved_artifact_count: transition.moved_artifacts.len(),
                    reclaimed_generation_count: 0,
                    retained_reader_generation_count: 0,
                    detail: status.detail,
                });
            }
        }

        let receipt = lifecycle
            .rebuild(|update| match progress(map_lifecycle_progress(update)) {
                DerivedHistoryControl::Continue => LifecycleControl::Continue,
                DerivedHistoryControl::Cancel => LifecycleControl::Cancel,
            })
            .map_err(|error| error.to_string())?;
        self.runtime.clear_background_failure();
        Ok(DerivedHistoryLifecycleReceipt {
            availability: map_availability(receipt.availability),
            generation_id: receipt.generation_id,
            head_sequence: Some(receipt.head_sequence),
            rebuilt: true,
            transition: mapped_transition,
            moved_artifact_count: transition.moved_artifacts.len(),
            reclaimed_generation_count: receipt.reclaimed_generation_count,
            retained_reader_generation_count: receipt.retained_reader_generation_count,
            detail: receipt.reclaim_detail,
        })
    }

    /// Whether an active data route would serve a validated current generation
    /// now, observed without discovery side effects (INV-2).
    #[doc(hidden)]
    /// Run one request discovery so this process selects its current
    /// generation when a validated one exists, exactly as a derived data
    /// request does (observation-class: it may request the existing
    /// maintenance-only worker, never builds, waits or moves state aside).
    /// Returns whether a current generation is selected afterwards. Elected
    /// authoritative reads call this before binding their page stamp so the
    /// stamp matches the derived lane regardless of request order.
    pub fn select_current_generation(&self) -> bool {
        matches!(self.current(), Ok(CurrentRead::Ready(_)))
    }

    pub fn observe_serving_current(&self) -> bool {
        self.is_active() && matches!(self.runtime.observe_current_readable(), Ok(true))
    }

    #[cfg(test)]
    fn runtime_cached_current_is_none(&self) -> bool {
        self.runtime.cached_current().is_none()
    }

    /// Start rebuilding a non-current active profile without delaying the
    /// caller. The lifecycle's store-scoped lease deduplicates concurrent
    /// Inspector processes; readers continue to report the typed lifecycle
    /// state until the immutable generation is published.
    #[doc(hidden)]
    pub fn start_background_rebuild(&self) -> Result<(), String> {
        self.runtime.start_background_rebuild()
    }

    /// Deliver cooperative cancellation without acquiring the worker handle or joining.
    #[doc(hidden)]
    pub fn request_background_cancel(&self) {
        self.runtime.request_background_cancel();
    }

    /// Cooperatively cancel and join this process's rebuild worker.
    ///
    /// Explicit cancellation stays latched so status and data-route discovery
    /// cannot immediately start a replacement worker. Only an explicit retry
    /// clears the latch.
    ///
    /// Cancellation is observed at bounded bootstrap progress boundaries and
    /// between retry waits. Once the completion-last publication critical
    /// section begins, publication wins and the join returns the new Current
    /// state rather than abandoning a half-published generation.
    #[doc(hidden)]
    pub fn cancel_background_rebuild(&self) -> Result<(), String> {
        self.runtime.cancel_background_rebuild()
    }

    /// Cancel any local worker, join it, and start one fresh lifecycle attempt.
    #[doc(hidden)]
    pub fn restart_background_rebuild(&self) -> Result<(), String> {
        self.runtime.restart_background_rebuild()
    }

    pub fn history(
        &self,
        query: &HistoryQuery,
        page: &HistoryPage,
        config: &BaseProjectionConfig,
    ) -> Result<DerivedHistoryRoute<DerivedHistoryPage>, String> {
        self.history_inner(query, page, config, |_| {})
    }

    #[cfg(test)]
    pub(in crate::session) fn history_with_hook(
        &self,
        query: &HistoryQuery,
        page: &HistoryPage,
        config: &BaseProjectionConfig,
        hook: impl FnMut(LegacyHistoryReadBoundary),
    ) -> Result<DerivedHistoryRoute<DerivedHistoryPage>, String> {
        self.history_inner(query, page, config, hook)
    }

    fn history_inner(
        &self,
        query: &HistoryQuery,
        page: &HistoryPage,
        config: &BaseProjectionConfig,
        mut hook: impl FnMut(LegacyHistoryReadBoundary),
    ) -> Result<DerivedHistoryRoute<DerivedHistoryPage>, String> {
        let Some((store_identity, backend)) = self.runtime.active_context() else {
            return Ok(DerivedHistoryRoute::Off);
        };
        if !query.q.trim().is_empty() {
            return Ok(DerivedHistoryRoute::ExhaustiveSearchFallback);
        }
        let current = match self.current()? {
            CurrentRead::Ready(current) => current,
            CurrentRead::Unavailable(status) => {
                return Ok(DerivedHistoryRoute::Unavailable(status));
            }
        };
        let service = current.service();
        let context = match service
            .legacy_read_context()
            .map_err(|error| error.to_string())?
        {
            LocatorRead::Ready(context) => context,
            LocatorRead::CatchUpRequired { .. } => {
                return Ok(DerivedHistoryRoute::Unavailable(catching_up_status()));
            }
        };
        hook(LegacyHistoryReadBoundary::ContextRead);
        let LegacyReadContext {
            connection,
            state,
            as_of,
        } = context;
        let outcome = history_page_body(
            service,
            backend,
            store_identity,
            &connection,
            &state,
            as_of,
            query,
            page,
            config,
        );
        let route = legacy_terminal(
            service,
            as_of,
            outcome.map(DerivedHistoryRoute::Ready),
            || DerivedHistoryRoute::Unavailable(catching_up_status()),
        )?;
        if let DerivedHistoryRoute::Ready(page) = &route {
            record_active_ownership(&page.entries);
        }
        Ok(route)
    }

    pub fn new_count(
        &self,
        query: &HistoryQuery,
        since: &HistoryCursor,
    ) -> Result<DerivedHistoryRoute<DerivedHistoryNewCount>, String> {
        self.new_count_inner(query, since, |_| {})
    }

    #[cfg(test)]
    pub(in crate::session) fn new_count_with_hook(
        &self,
        query: &HistoryQuery,
        since: &HistoryCursor,
        hook: impl FnMut(LegacyHistoryReadBoundary),
    ) -> Result<DerivedHistoryRoute<DerivedHistoryNewCount>, String> {
        self.new_count_inner(query, since, hook)
    }

    fn new_count_inner(
        &self,
        query: &HistoryQuery,
        since: &HistoryCursor,
        mut hook: impl FnMut(LegacyHistoryReadBoundary),
    ) -> Result<DerivedHistoryRoute<DerivedHistoryNewCount>, String> {
        let Some((store_identity, _)) = self.runtime.active_context() else {
            return Ok(DerivedHistoryRoute::Off);
        };
        if !query.q.trim().is_empty() {
            return Ok(DerivedHistoryRoute::ExhaustiveSearchFallback);
        }
        let current = match self.current()? {
            CurrentRead::Ready(current) => current,
            CurrentRead::Unavailable(status) => {
                return Ok(DerivedHistoryRoute::Unavailable(status));
            }
        };
        let service = current.service();
        let context = match service
            .legacy_read_context()
            .map_err(|error| error.to_string())?
        {
            LocatorRead::Ready(context) => context,
            LocatorRead::CatchUpRequired { .. } => {
                return Ok(DerivedHistoryRoute::Unavailable(catching_up_status()));
            }
        };
        hook(LegacyHistoryReadBoundary::CheckpointRead);
        let LegacyReadContext {
            connection,
            state: _,
            as_of,
        } = context;
        let outcome = count_new_rows(&connection, query, since).and_then(|new_count| {
            Ok(DerivedHistoryNewCount {
                projection_stamp: projection_stamp(store_identity, as_of)?,
                new_count,
            })
        });
        legacy_terminal(
            service,
            as_of,
            outcome.map(DerivedHistoryRoute::Ready),
            || DerivedHistoryRoute::Unavailable(catching_up_status()),
        )
    }

    pub fn freshness(&self) -> Result<DerivedHistoryRoute<DerivedHistoryFreshness>, String> {
        let Some((store_identity, _)) = self.runtime.active_context() else {
            return Ok(DerivedHistoryRoute::Off);
        };
        let current = match self.current()? {
            CurrentRead::Ready(current) => current,
            CurrentRead::Unavailable(status) => {
                return Ok(DerivedHistoryRoute::Unavailable(status));
            }
        };
        let service = current.service();
        let observed = service
            .truth_head()
            .map_err(|error| error.to_string())?
            .cursor;
        let as_of = service
            .locator_checkpoint()
            .map_err(|error| error.to_string())?;
        if as_of != observed {
            return Ok(DerivedHistoryRoute::Unavailable(catching_up_status()));
        }
        Ok(DerivedHistoryRoute::Ready(DerivedHistoryFreshness {
            projection_stamp: projection_stamp(store_identity, as_of)?,
            event_count: as_of.sequence,
        }))
    }

    pub(super) fn current(&self) -> Result<CurrentRead, String> {
        match self.runtime.current()? {
            RuntimeCurrentRead::Ready(current) => Ok(CurrentRead::Ready(current)),
            RuntimeCurrentRead::Unavailable(status) => {
                Ok(CurrentRead::Unavailable(DerivedHistoryStatus {
                    availability: map_availability(status.availability),
                    detail: status.detail,
                }))
            }
        }
    }
}

impl DerivedHistoryMaintenance {
    fn status_read_only(
        &self,
        rebuild_in_flight: bool,
        rebuild_paused: bool,
    ) -> DerivedHistoryLifecycleStatus {
        let discovery = DerivedStorageLayout::discover(&self.store_root);
        let DerivedStorageDiscovery::Selected(layout) = discovery else {
            let DerivedStorageDiscovery::Conflict { stable, legacy } = discovery else {
                unreachable!("derived storage discovery is exhaustive")
            };
            return DerivedHistoryLifecycleStatus {
                active: true,
                availability: DerivedHistoryAvailability::Unavailable,
                namespace: DerivedHistoryNamespace::Conflict,
                generation_id: None,
                phase: None,
                completed_events: None,
                total_events: None,
                completed_bytes: None,
                elapsed_milliseconds: None,
                eta_milliseconds: None,
                detail: Some(NAMESPACE_CONFLICT_DETAIL.to_owned()),
                reason: None,
                rebuild_in_flight,
                rebuild_paused,
                authority_gap: None,
                writer_diagnostics: Vec::new(),
                conflict_paths: Some(DerivedHistoryConflictPaths {
                    stable: stable.root(),
                    legacy: legacy.root(),
                }),
            };
        };
        let namespace = map_namespace(layout.namespace());
        match self.lifecycle().and_then(|lifecycle| {
            lifecycle
                .status_read_only()
                .map_err(|error| error.to_string())
        }) {
            Ok(observed) => DerivedHistoryLifecycleStatus {
                active: true,
                availability: map_availability(observed.availability),
                namespace,
                generation_id: observed.generation_id,
                phase: observed.phase.map(map_progress_phase),
                completed_events: observed.completed,
                total_events: observed.total,
                completed_bytes: observed.bytes_processed,
                elapsed_milliseconds: observed.elapsed_ms,
                eta_milliseconds: observed.estimated_remaining_ms,
                detail: observed.detail,
                reason: observed
                    .journal_unavailable
                    .as_ref()
                    .map(|_| DerivedHistoryUnavailableReason::JournalUnavailable),
                rebuild_in_flight,
                rebuild_paused,
                authority_gap: observed.authority_gap.map(map_authority_gap),
                writer_diagnostics: Vec::new(),
                conflict_paths: None,
            },
            Err(error) => DerivedHistoryLifecycleStatus {
                active: true,
                availability: DerivedHistoryAvailability::Unavailable,
                namespace,
                generation_id: None,
                phase: None,
                completed_events: None,
                total_events: None,
                completed_bytes: None,
                elapsed_milliseconds: None,
                eta_milliseconds: None,
                detail: Some(error),
                reason: None,
                rebuild_in_flight,
                rebuild_paused,
                authority_gap: None,
                writer_diagnostics: Vec::new(),
                conflict_paths: None,
            },
        }
    }
}

pub(super) enum CurrentRead {
    Ready(Arc<CurrentGeneration>),
    Unavailable(DerivedHistoryStatus),
}

struct HistorySelection {
    event_ids: Vec<String>,
    facets: BTreeMap<String, usize>,
    match_count: usize,
    offset: usize,
    match_index: Option<usize>,
    distinct_values: DistinctValues,
}

fn select_history_rows(
    connection: &rusqlite::Connection,
    query: &HistoryQuery,
    page: &HistoryPage,
) -> Result<HistorySelection, String> {
    let (page_predicate, page_parameters) = history_predicate(query, true);
    let (facet_predicate, facet_parameters) = history_predicate(query, false);
    let match_count = query_count(connection, &page_predicate, &page_parameters)?;
    let facets = query_facets(connection, &facet_predicate, &facet_parameters)?;
    let distinct_values = query_distinct_values(connection)?;
    let (offset, match_index, at_absent) = resolve_history_offset(
        connection,
        query,
        page,
        &page_predicate,
        &page_parameters,
        match_count,
    )?;
    if at_absent {
        return Ok(HistorySelection {
            event_ids: Vec::new(),
            facets,
            match_count,
            offset: 0,
            match_index: None,
            distinct_values,
        });
    }
    let event_ids = query_page_ids(
        connection,
        query,
        page,
        &page_predicate,
        &page_parameters,
        offset,
        match_count,
    )?;
    Ok(HistorySelection {
        event_ids,
        facets,
        match_count,
        offset,
        match_index,
        distinct_values,
    })
}

fn history_predicate(query: &HistoryQuery, include_types: bool) -> (String, Vec<Value>) {
    let mut predicates = Vec::new();
    let mut parameters = Vec::new();
    if let Some(track) = &query.track {
        predicates.push("lower(coalesce(track_id, '')) = lower(?)".to_owned());
        parameters.push(track.clone().into());
    }
    if let Some(snapshot) = &query.snapshot {
        predicates.push("object_id = ?".to_owned());
        parameters.push(snapshot.clone().into());
    }
    if let Some(revision) = &query.revision {
        predicates.push("revision_id = ?".to_owned());
        parameters.push(revision.as_str().to_owned().into());
    }
    if let Some(revisions) = &query.revisions {
        push_set_predicate(
            &mut predicates,
            &mut parameters,
            "revision_id",
            revisions
                .iter()
                .map(|revision| revision.as_str().to_owned()),
        );
    }
    if include_types && let Some(types) = &query.types {
        push_set_predicate(
            &mut predicates,
            &mut parameters,
            "event_type",
            types.iter().cloned(),
        );
    }
    if predicates.is_empty() {
        ("1 = 1".to_owned(), parameters)
    } else {
        (predicates.join(" AND "), parameters)
    }
}

fn push_set_predicate(
    predicates: &mut Vec<String>,
    parameters: &mut Vec<Value>,
    column: &str,
    values: impl IntoIterator<Item = String>,
) {
    let values = values.into_iter().collect::<Vec<_>>();
    if values.is_empty() {
        predicates.push("0 = 1".to_owned());
        return;
    }
    predicates.push(format!(
        "{column} IN ({})",
        std::iter::repeat_n("?", values.len())
            .collect::<Vec<_>>()
            .join(", ")
    ));
    parameters.extend(values.into_iter().map(Value::from));
}

fn query_count(
    connection: &rusqlite::Connection,
    predicate: &str,
    parameters: &[Value],
) -> Result<usize, String> {
    query_selected_count(
        connection,
        REVIEW_EVENT_CTE,
        "review_event",
        predicate,
        parameters,
    )
}

fn query_facets(
    connection: &rusqlite::Connection,
    predicate: &str,
    parameters: &[Value],
) -> Result<BTreeMap<String, usize>, String> {
    query_selected_facets(
        connection,
        REVIEW_EVENT_CTE,
        "review_event",
        predicate,
        parameters,
    )
}

/// Shared count primitive for the legacy and Change-aware product-history
/// selectors. Callers own predicate compilation; this function owns the one
/// count shape and checked integer conversion.
pub(super) fn query_selected_count(
    connection: &rusqlite::Connection,
    cte: &str,
    relation: &str,
    predicate: &str,
    parameters: &[Value],
) -> Result<usize, String> {
    let sql = format!("{cte} SELECT count(*) FROM {relation} WHERE {predicate}");
    query_count_sql(connection, &sql, parameters)
}

/// Shared event-type facet primitive. The caller supplies the predicate with
/// only the URL event-type set removed, preserving the public facet contract.
pub(super) fn query_selected_facets(
    connection: &rusqlite::Connection,
    cte: &str,
    relation: &str,
    predicate: &str,
    parameters: &[Value],
) -> Result<BTreeMap<String, usize>, String> {
    let sql = format!(
        "{cte}
         SELECT event_type, count(*)
         FROM {relation}
         WHERE {predicate}
         GROUP BY event_type
         ORDER BY event_type"
    );
    let mut statement = connection
        .prepare(&sql)
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(parameters.iter()), |row| {
            crate::session::derived_access::owned_row_charge(row)?;
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|error| error.to_string())?;
    let mut facets = BTreeMap::new();
    for row in rows {
        let (event_type, count) = row.map_err(|error| error.to_string())?;
        facets.insert(
            event_type,
            usize::try_from(count).map_err(|_| "negative facet count".to_owned())?,
        );
    }
    Ok(facets)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SelectedHistoryKey {
    pub(super) occurred_at: String,
    pub(super) event_id: String,
}

/// Resolve one selected event key from the same predicate snapshot.
pub(super) fn query_selected_key(
    connection: &rusqlite::Connection,
    cte: &str,
    relation: &str,
    predicate: &str,
    parameters: &[Value],
    event_id: &str,
) -> Result<Option<SelectedHistoryKey>, String> {
    let sql = format!(
        "{cte}
         SELECT normalized_occurred_at, event_id
         FROM {relation}
         WHERE {predicate} AND event_id = ?"
    );
    let mut values = parameters.to_vec();
    values.push(event_id.to_owned().into());
    connection
        .query_row(&sql, rusqlite::params_from_iter(values.iter()), |row| {
            crate::session::derived_access::owned_row_charge(row)?;
            Ok(SelectedHistoryKey {
                occurred_at: row.get(0)?,
                event_id: row.get(1)?,
            })
        })
        .optional()
        .map_err(|error| error.to_string())
}

/// Count rows that precede `key` in one normalized selected order.
#[allow(clippy::too_many_arguments)]
pub(super) fn query_selected_index(
    connection: &rusqlite::Connection,
    cte: &str,
    relation: &str,
    predicate: &str,
    parameters: &[Value],
    key: &SelectedHistoryKey,
    descending: bool,
    inclusive: bool,
) -> Result<usize, String> {
    let (occurred_comparison, event_comparison) = match (descending, inclusive) {
        (false, false) => ("<", "<"),
        (false, true) => ("<", "<="),
        (true, false) => (">", ">"),
        (true, true) => (">", ">="),
    };
    let sql = format!(
        "{cte}
         SELECT count(*) FROM {relation}
         WHERE {predicate}
           AND (
               normalized_occurred_at {occurred_comparison} ?
               OR (
                   normalized_occurred_at = ?
                   AND event_id {event_comparison} ?
               )
           )"
    );
    let mut values = parameters.to_vec();
    values.extend([
        key.occurred_at.clone().into(),
        key.occurred_at.clone().into(),
        key.event_id.clone().into(),
    ]);
    query_count_sql(connection, &sql, &values)
}

/// Select one normalized window from a caller-supplied predicate. The same
/// primitive backs both product History and Change-aware Timeline paging.
#[allow(clippy::too_many_arguments)]
pub(super) fn query_selected_window(
    connection: &rusqlite::Connection,
    cte: &str,
    relation: &str,
    predicate: &str,
    parameters: &[Value],
    descending: bool,
    limit: usize,
    offset: usize,
) -> Result<Vec<SelectedHistoryKey>, String> {
    let direction = if descending { "DESC" } else { "ASC" };
    let sql = format!(
        "{cte}
         SELECT normalized_occurred_at, event_id
         FROM {relation}
         WHERE {predicate}
         ORDER BY normalized_occurred_at {direction}, event_id {direction}
         LIMIT ? OFFSET ?"
    );
    let mut values = parameters.to_vec();
    values.extend([
        to_sql_integer(limit)?.into(),
        to_sql_integer(offset)?.into(),
    ]);
    let mut statement = connection
        .prepare(&sql)
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
            crate::session::derived_access::owned_row_charge(row)?;
            Ok(SelectedHistoryKey {
                occurred_at: row.get(0)?,
                event_id: row.get(1)?,
            })
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

fn query_distinct_values(connection: &rusqlite::Connection) -> Result<DistinctValues, String> {
    fn strings(connection: &rusqlite::Connection, sql: &str) -> Result<Vec<String>, String> {
        let mut statement = connection.prepare(sql).map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())
    }
    Ok(DistinctValues {
        track: strings(
            connection,
            &format!(
                "{REVIEW_EVENT_CTE}
                 SELECT DISTINCT lower(track_id)
                 FROM review_event
                 WHERE track_id IS NOT NULL AND track_id != ''
                 ORDER BY lower(track_id)"
            ),
        )?,
        actor: strings(
            connection,
            &format!(
                "{REVIEW_EVENT_CTE}
                 SELECT DISTINCT lower(actor_id)
                 FROM review_event
                 WHERE actor_id != ''
                 ORDER BY lower(actor_id)"
            ),
        )?,
        tag: strings(
            connection,
            "SELECT DISTINCT tag_key FROM product_history_tag ORDER BY tag_key",
        )?,
    })
}

fn resolve_history_offset(
    connection: &rusqlite::Connection,
    query: &HistoryQuery,
    page: &HistoryPage,
    predicate: &str,
    parameters: &[Value],
    match_count: usize,
) -> Result<(usize, Option<usize>, bool), String> {
    if let Some(after) = &page.after {
        if query.order == HistoryOrder::Desc {
            return Err("descending history does not support continuation cursors".to_owned());
        }
        let occurred_at = normalized_history_cursor(after);
        let sql = format!(
            "{REVIEW_EVENT_CTE}
             SELECT count(*) FROM review_event
             WHERE {predicate}
               AND (
                   normalized_occurred_at < ?
                   OR (normalized_occurred_at = ? AND event_id <= ?)
               )"
        );
        let mut before_parameters = parameters.to_vec();
        before_parameters.extend([
            occurred_at.clone().into(),
            occurred_at.into(),
            after.event_id.as_str().to_owned().into(),
        ]);
        return Ok((
            query_count_sql(connection, &sql, &before_parameters)?,
            None,
            false,
        ));
    }
    let Some(at) = &page.at else {
        return Ok((page.offset.unwrap_or(0).min(match_count), None, false));
    };
    let sql = format!(
        "{REVIEW_EVENT_CTE}
         SELECT normalized_occurred_at, event_id
         FROM review_event
         WHERE {predicate} AND event_id = ?"
    );
    let mut target_parameters = parameters.to_vec();
    target_parameters.push(at.as_str().to_owned().into());
    let target = connection
        .query_row(
            &sql,
            rusqlite::params_from_iter(target_parameters.iter()),
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let Some((occurred_at, event_id)) = target else {
        return Ok((0, None, true));
    };
    let comparison = match query.order {
        HistoryOrder::Asc => {
            "(normalized_occurred_at < ? OR \
              (normalized_occurred_at = ? AND event_id < ?))"
        }
        HistoryOrder::Desc => {
            "(normalized_occurred_at > ? OR \
              (normalized_occurred_at = ? AND event_id > ?))"
        }
    };
    let count_sql = format!(
        "{REVIEW_EVENT_CTE}
         SELECT count(*) FROM review_event
         WHERE {predicate} AND {comparison}"
    );
    let mut count_parameters = parameters.to_vec();
    count_parameters.extend([
        occurred_at.clone().into(),
        occurred_at.into(),
        event_id.into(),
    ]);
    let index = query_count_sql(connection, &count_sql, &count_parameters)?;
    let offset = match page.limit {
        Some(0) => 0,
        Some(limit) => (index / limit) * limit,
        None => 0,
    };
    Ok((offset, Some(index), false))
}

fn query_count_sql(
    connection: &rusqlite::Connection,
    sql: &str,
    parameters: &[Value],
) -> Result<usize, String> {
    let count = connection
        .query_row(sql, rusqlite::params_from_iter(parameters.iter()), |row| {
            row.get::<_, i64>(0)
        })
        .map_err(|error| error.to_string())?;
    usize::try_from(count).map_err(|_| "negative history count".to_owned())
}

fn query_page_ids(
    connection: &rusqlite::Connection,
    query: &HistoryQuery,
    page: &HistoryPage,
    predicate: &str,
    parameters: &[Value],
    offset: usize,
    match_count: usize,
) -> Result<Vec<String>, String> {
    let mut page_predicate = predicate.to_owned();
    let mut page_parameters = parameters.to_vec();
    if let Some(after) = &page.after {
        if query.order == HistoryOrder::Desc {
            return Err("descending history does not support continuation cursors".to_owned());
        }
        let occurred_at = normalized_history_cursor(after);
        page_predicate.push_str(
            " AND (normalized_occurred_at > ? OR \
             (normalized_occurred_at = ? AND event_id > ?))",
        );
        page_parameters.extend([
            occurred_at.clone().into(),
            occurred_at.into(),
            after.event_id.as_str().to_owned().into(),
        ]);
    }
    let selected_offset = if page.after.is_some() { 0 } else { offset };
    let limit = page
        .limit
        .unwrap_or_else(|| match_count.saturating_sub(selected_offset))
        .min(match_count);
    query_selected_window(
        connection,
        REVIEW_EVENT_CTE,
        "review_event",
        &page_predicate,
        &page_parameters,
        query.order == HistoryOrder::Desc,
        limit,
        selected_offset,
    )
    .map(|rows| rows.into_iter().map(|row| row.event_id).collect())
}

fn count_new_rows(
    connection: &rusqlite::Connection,
    query: &HistoryQuery,
    since: &HistoryCursor,
) -> Result<usize, String> {
    let (predicate, mut parameters) = history_predicate(query, true);
    let occurred_at = normalized_history_cursor(since);
    let sql = format!(
        "{REVIEW_EVENT_CTE}
         SELECT count(*)
         FROM review_event
         WHERE {predicate}
           AND (
               normalized_occurred_at > ?
               OR (normalized_occurred_at = ? AND event_id > ?)
           )"
    );
    parameters.extend([
        occurred_at.clone().into(),
        occurred_at.into(),
        since.event_id.as_str().to_owned().into(),
    ]);
    query_count_sql(connection, &sql, &parameters)
}

fn normalized_history_cursor(cursor: &HistoryCursor) -> String {
    // The authoritative in-memory order places unparseable instants before all
    // parsed instants. Derived rows are always normalized and non-empty, so the
    // empty SQLite key preserves that tolerant legacy behavior.
    normalize_occurred_at(&cursor.occurred_at).unwrap_or_default()
}

pub(super) fn hydrate_events(
    service: &super::service::DerivedAccessService,
    event_ids: &[String],
    as_of: TruthCursor,
) -> Result<Vec<ShoreEvent>, String> {
    match service
        .semantic_ids_at(event_ids, as_of)
        .map_err(|error| error.to_string())?
    {
        LocatorRead::Ready(events) => event_ids
            .iter()
            .zip(events)
            .map(|(event_id, event)| {
                event.ok_or_else(|| format!("selected authoritative event {event_id} is absent"))
            })
            .collect(),
        LocatorRead::CatchUpRequired { .. } => {
            Err("derived history became stale during selected hydration".to_owned())
        }
    }
}

pub(super) fn state_diagnostics(
    state: &SemanticStateSnapshot,
) -> Result<Vec<ProjectionDiagnostic>, String> {
    state
        .diagnostics
        .iter()
        .cloned()
        .map(|diagnostic| serde_json::from_value(diagnostic).map_err(|error| error.to_string()))
        .collect()
}

fn record_active_ownership(entries: &[ReviewHistoryEntry]) {
    #[cfg(any(test, feature = "longitudinal-counting"))]
    {
        crate::bench_support::longitudinal::set_retained_hydrated_history_entries(entries.len());
        crate::bench_support::longitudinal::set_retained_search_record_strings(0);
        crate::bench_support::longitudinal::set_retained_search_record_field_bytes(0);
        crate::bench_support::longitudinal::set_retained_decoded_events(entries.len());
    }
    #[cfg(not(any(test, feature = "longitudinal-counting")))]
    let _ = entries;
}

fn to_sql_integer(value: impl TryInto<i64>) -> Result<i64, String> {
    value
        .try_into()
        .map_err(|_| "history value does not fit SQLite INTEGER".to_owned())
}

/// What a read-only probe of the store's change journal established.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum JournalProbe {
    /// The volume's NTFS change journal answered with a native cursor.
    Active,
    /// The volume reported that it has no active change journal.
    Unavailable(crate::error::JournalUnavailable),
    /// Nothing was proven either way: the probe failed, the journal was never
    /// queried, or this platform has no journal to query.
    Inconclusive,
}

impl JournalProbe {
    /// Classify a change-stamp capture. Only a stamp carrying a native cursor
    /// proves the journal was queried and answered.
    #[cfg_attr(not(any(test, windows)), allow(dead_code))]
    fn from_change_stamp(
        stamp: crate::error::Result<crate::session::store::backend::JournalChangeStamp>,
    ) -> Self {
        use crate::session::store::backend::JournalChangeStamp;
        match stamp {
            Ok(JournalChangeStamp::Observed {
                native_cursor: Some(_),
                ..
            }) => Self::Active,
            Err(crate::error::ShoreError::JournalUnavailable(unavailable)) => {
                Self::Unavailable(unavailable)
            }
            Ok(_) | Err(_) => Self::Inconclusive,
        }
    }
}

fn map_availability(value: DerivedAccessAvailability) -> DerivedHistoryAvailability {
    match value {
        DerivedAccessAvailability::Absent => DerivedHistoryAvailability::Absent,
        DerivedAccessAvailability::Bootstrapping => DerivedHistoryAvailability::Bootstrapping,
        DerivedAccessAvailability::Current => DerivedHistoryAvailability::Current,
        DerivedAccessAvailability::CatchingUp => DerivedHistoryAvailability::CatchingUp,
        DerivedAccessAvailability::RebuildRequired => DerivedHistoryAvailability::RebuildRequired,
        DerivedAccessAvailability::Quarantined => DerivedHistoryAvailability::Quarantined,
        DerivedAccessAvailability::Unavailable => DerivedHistoryAvailability::Unavailable,
    }
}

fn map_authority_gap(gap: AuthorityGap) -> DerivedHistoryAuthorityGap {
    DerivedHistoryAuthorityGap {
        mechanism: gap.mechanism,
        verdict: format!("{:?}", gap.verdict).to_ascii_lowercase(),
        recorded_head: DerivedHistoryRecordedHead {
            epoch: gap.recorded_head.epoch,
            sequence: gap.recorded_head.sequence,
        },
        recorded_authority: gap.recorded_authority,
        observed_authority: gap.observed_authority,
    }
}

fn map_namespace(value: DerivedStorageNamespace) -> DerivedHistoryNamespace {
    match value {
        DerivedStorageNamespace::Stable => DerivedHistoryNamespace::Stable,
        DerivedStorageNamespace::Legacy => DerivedHistoryNamespace::Legacy,
    }
}

fn namespace_for_layout(layout: &super::generation::GenerationLayout) -> DerivedHistoryNamespace {
    map_namespace(layout.namespace())
}

fn map_transition(value: DerivedStorageTransition) -> DerivedHistoryTransition {
    match value {
        DerivedStorageTransition::NotNeeded => DerivedHistoryTransition::NotNeeded,
        DerivedStorageTransition::Deferred => DerivedHistoryTransition::Deferred,
        DerivedStorageTransition::Moved => DerivedHistoryTransition::Moved,
        DerivedStorageTransition::Conflict => DerivedHistoryTransition::Conflict,
    }
}

fn map_lifecycle_progress(value: LifecycleProgress) -> DerivedHistoryProgress {
    DerivedHistoryProgress {
        phase: map_progress_phase(value.phase),
        completed_events: value.completed,
        total_events: value.total,
        completed_bytes: value.bytes_processed,
        elapsed_milliseconds: value.elapsed_ms,
        eta_milliseconds: value.estimated_remaining_ms,
    }
}

fn map_progress_phase(
    value: super::generation::GenerationProgressPhase,
) -> DerivedHistoryProgressPhase {
    match value {
        super::generation::GenerationProgressPhase::CursorPopulation => {
            DerivedHistoryProgressPhase::CursorPopulation
        }
        super::generation::GenerationProgressPhase::ProjectionPopulation => {
            DerivedHistoryProgressPhase::ProjectionPopulation
        }
        super::generation::GenerationProgressPhase::StrictVerification => {
            DerivedHistoryProgressPhase::StrictVerification
        }
        super::generation::GenerationProgressPhase::Finalizing => {
            DerivedHistoryProgressPhase::Finalizing
        }
    }
}

fn unavailable_lifecycle_status(
    observed: super::lifecycle::LifecycleStatus,
    fallback_detail: &str,
) -> DerivedHistoryStatus {
    let availability = map_availability(observed.availability);
    DerivedHistoryStatus {
        availability: if availability == DerivedHistoryAvailability::Current {
            DerivedHistoryAvailability::Unavailable
        } else {
            availability
        },
        detail: observed.detail.or_else(|| Some(fallback_detail.to_owned())),
    }
}

fn status(
    availability: DerivedHistoryAvailability,
    detail: impl Into<String>,
) -> DerivedHistoryStatus {
    DerivedHistoryStatus {
        availability,
        detail: Some(detail.into()),
    }
}

/// True when the locator checkpoint still equals the checkpoint a legacy
/// response was derived from.
fn legacy_postflight(
    service: &super::service::DerivedAccessService,
    as_of: TruthCursor,
) -> Result<bool, String> {
    let now = service
        .locator_checkpoint()
        .map_err(|error| error.to_string())?;
    Ok(now == as_of)
}

/// Terminal decision for a legacy response: the checkpoint is re-read as the
/// last statement before a `Ready`. The reads between the context and this
/// point run in separate implicit snapshots, some carry no checkpoint bound,
/// and a `sequence <= as_of` bound does not freeze representative rows that a
/// later canonical carrier replaces; so any movement turns the outcome, whether
/// a built response or a body error caused by that movement, into the route's
/// existing refusal instead of a response mixing two checkpoints.
pub(super) fn legacy_terminal<T>(
    service: &super::service::DerivedAccessService,
    as_of: TruthCursor,
    outcome: Result<T, String>,
    stale: impl FnOnce() -> T,
) -> Result<T, String> {
    if !legacy_postflight(service, as_of)? {
        return Ok(stale());
    }
    outcome
}

#[allow(clippy::too_many_arguments)]
fn history_page_body(
    service: &super::service::DerivedAccessService,
    backend: &StoreBackend,
    store_identity: &str,
    connection: &rusqlite::Connection,
    state: &SemanticStateSnapshot,
    as_of: TruthCursor,
    query: &HistoryQuery,
    page: &HistoryPage,
    config: &BaseProjectionConfig,
) -> Result<DerivedHistoryPage, String> {
    let selection = select_history_rows(connection, query, page)?;
    let selected = hydrate_events(service, &selection.event_ids, as_of)?;
    let support_ids = support_event_ids(connection, &selected, as_of)?;
    let mut support = selected.clone();
    support.extend(hydrate_events(service, &support_ids, as_of)?);
    support.sort_by(|left, right| left.event_id.cmp(&right.event_id));
    support.dedup_by(|left, right| left.event_id == right.event_id);
    let (entries, body_diagnostics) =
        history_entries_from_selected_events(&selected, &support, config, backend)
            .map_err(|error| error.to_string())?;
    let mut diagnostics = state_diagnostics(state)?;
    diagnostics.extend(body_diagnostics);
    Ok(DerivedHistoryPage {
        projection_stamp: projection_stamp(store_identity, as_of)?,
        event_count: state.event_count,
        entries,
        facets: selection.facets,
        match_count: selection.match_count,
        offset: selection.offset,
        match_index: selection.match_index,
        diagnostics,
        query_notices: Vec::new(),
        distinct_values: selection.distinct_values,
    })
}

pub(super) fn catching_up_status() -> DerivedHistoryStatus {
    status(
        DerivedHistoryAvailability::CatchingUp,
        "derived history is catching up to authoritative truth",
    )
}

pub(super) fn projection_stamp(
    store_identity: &str,
    cursor: TruthCursor,
) -> Result<String, String> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct StampMaterial<'a> {
        schema: &'static str,
        store_identity: &'a str,
        profile: &'static str,
        schema_version: &'static str,
        epoch: u64,
        applied_sequence: u64,
    }

    let material = serde_json::to_value(StampMaterial {
        schema: PROJECTION_STAMP_SCHEMA_V1,
        store_identity,
        profile: ACTIVE_PROFILE,
        schema_version: PRODUCT_HISTORY_SCHEMA_V5,
        epoch: cursor.epoch,
        applied_sequence: cursor.sequence,
    })
    .map_err(|error| error.to_string())?;
    sha256_json_prefixed(&material).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use rusqlite::limits::Limit;
    use tempfile::TempDir;

    use super::*;
    use crate::model::{
        EngagementId, InputRequestId, InputRequestResponseId, JournalId, ObjectId, ObservationId,
        ReviewTargetRef, RevisionId, TargetRef, TaskTargetRef, TrackId, WorkObjectId,
    };
    use crate::session::derived_access::attention::{
        DerivedAttentionRoute, LegacyAttentionReadBoundary,
    };
    use crate::session::derived_access::authority_check_override::{
        AuthorityCheckSite, changed_check, queue_authority_check,
        queue_authority_journal_unavailable, queue_status_probe, take_queued_authority_check,
        take_queued_authority_journal_unavailable, unproven_check,
    };
    use crate::session::derived_access::generation::{GenerationProgress, GenerationProgressPhase};
    use crate::session::derived_access::lifecycle::LifecycleControl;
    use crate::session::derived_access::sqlite::StoreWriterLock;
    use crate::session::derived_access::writer::{
        DerivedWriteCoordinator, take_process_diagnostics,
    };
    use crate::session::event::{
        AssertionMode, EventTarget, EventType, InputRequestResponseOutcome,
        ReviewInitializedPayload, ReviewObservationRecordedPayload, Revision, ShoreEvent,
        WorkObjectProposal, WorkObjectProposedPayload, Writer,
    };
    use crate::session::projection::test_support::{
        task_input_request_event_with_target, user_response_event,
    };
    use crate::session::store::authority_lock::StoreAuthorityLock;
    use crate::session::store::backend::JournalChangeCheck;
    use crate::session::store::capabilities::{
        CapabilityFixtureState, write_capability_fixture_for_test,
    };
    use crate::session::store::resolution::resolve_store;
    use crate::session::workflow::history_base_from_events;
    use crate::session::{EventStore, EventWriteOutcome, apply_history_query, count_new_since};
    use crate::test_timing::{HANG_GUARD, spawn_bounded};

    fn active_history(event_count: usize) -> (TempDir, DerivedHistoryAccess) {
        active_history_from_events((0..event_count).map(review_initialized).collect::<Vec<_>>())
    }

    fn active_history_from_events(events: Vec<ShoreEvent>) -> (TempDir, DerivedHistoryAccess) {
        let (temp, access) = unbuilt_active_history_from_events(events);
        let lifecycle = access.lifecycle().expect("test access is active");
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        (temp, access)
    }

    /// Keep checkpoint movement under the hook's control. A Ready read can
    /// otherwise schedule native-cursor maintenance that competes with the
    /// product writer's intentionally nonblocking derived admission.
    fn governed_append_fixture(store_dir: &Path, access: &DerivedHistoryAccess) -> EventStore {
        access.pause_background_worker_for_test();
        let lifecycle = DerivedAccessLifecycle::new(
            DerivedAccessProfile::SqliteWalBodylessV1,
            store_dir,
            "store:test",
        )
        .expect("open governed lifecycle");
        let coordinator = DerivedWriteCoordinator::new(lifecycle).expect("admit governed writer");
        let diagnostics = coordinator.take_diagnostics();
        assert!(
            diagnostics.is_empty(),
            "fixture writer admission failed: {diagnostics:#?}"
        );
        EventStore::open(store_dir).with_coordinator(coordinator)
    }

    fn current_checkpoint(access: &DerivedHistoryAccess) -> TruthCursor {
        let current = match access.current().expect("read current generation") {
            CurrentRead::Ready(current) => current,
            CurrentRead::Unavailable(status) => panic!(
                "fixture checkpoint unavailable ({:?}: {:?}); append diagnostics: {:#?}",
                status.availability,
                status.detail,
                take_process_diagnostics()
            ),
        };
        current
            .service()
            .locator_checkpoint()
            .expect("read fixture checkpoint")
    }

    #[test]
    fn legacy_history_ready_response_derives_from_one_checkpoint() {
        let (temp, access) = active_history(2);
        let governed = governed_append_fixture(temp.path(), &access);
        let event = review_initialized(2);
        let epoch = current_checkpoint(&access).epoch;
        let before = current_checkpoint(&access).sequence;
        let config = BaseProjectionConfig::default();
        let route = access
            .history_with_hook(
                &HistoryQuery::default(),
                &HistoryPage::default(),
                &config,
                |boundary| {
                    assert_eq!(boundary, LegacyHistoryReadBoundary::ContextRead);
                    assert_eq!(
                        governed.record_event_once(&event).expect("governed append"),
                        EventWriteOutcome::Created
                    );
                    assert_eq!(
                        current_checkpoint(&access).sequence,
                        before + 1,
                        "fixture: append must advance the checkpoint by one"
                    );
                },
            )
            .unwrap();
        match route {
            DerivedHistoryRoute::Unavailable(status) => {
                assert_eq!(status.availability, DerivedHistoryAvailability::CatchingUp);
            }
            DerivedHistoryRoute::Ready(page) => {
                let expected = projection_stamp(
                    "store:test",
                    TruthCursor::new(epoch, u64::try_from(page.event_count).unwrap()),
                )
                .unwrap();
                assert_eq!(
                    page.projection_stamp, expected,
                    "stamp and event_count must derive from one checkpoint"
                );
                assert_eq!(
                    page.match_count, 2,
                    "selection counts must be bounded to the stamp's checkpoint"
                );
            }
            DerivedHistoryRoute::Off | DerivedHistoryRoute::ExhaustiveSearchFallback => {
                panic!("active history should route through the derived generation")
            }
        }
    }

    #[test]
    fn legacy_new_count_ready_response_derives_from_one_checkpoint() {
        let (temp, access) = active_history(2);
        let governed = governed_append_fixture(temp.path(), &access);
        let event = review_initialized(2);
        let first = review_initialized(0);
        let since = HistoryCursor {
            occurred_at: first.occurred_at.clone(),
            event_id: first.event_id.clone(),
        };
        let epoch = current_checkpoint(&access).epoch;
        let before = current_checkpoint(&access).sequence;
        let route = access
            .new_count_with_hook(&HistoryQuery::default(), &since, |boundary| {
                assert_eq!(boundary, LegacyHistoryReadBoundary::CheckpointRead);
                assert_eq!(
                    governed.record_event_once(&event).expect("governed append"),
                    EventWriteOutcome::Created
                );
                assert_eq!(
                    current_checkpoint(&access).sequence,
                    before + 1,
                    "fixture: append must advance the checkpoint by one"
                );
            })
            .unwrap();
        match route {
            DerivedHistoryRoute::Unavailable(status) => {
                assert_eq!(status.availability, DerivedHistoryAvailability::CatchingUp);
            }
            DerivedHistoryRoute::Ready(count) => {
                let stamped_at =
                    projection_stamp("store:test", TruthCursor::new(epoch, before)).unwrap();
                assert_eq!(
                    count.projection_stamp, stamped_at,
                    "the stamp was read before the append and must name that checkpoint"
                );
                assert_eq!(
                    count.new_count, 1,
                    "new_count must be bounded to the stamp's checkpoint"
                );
            }
            DerivedHistoryRoute::Off | DerivedHistoryRoute::ExhaustiveSearchFallback => {
                panic!("active new-count should route through the derived generation")
            }
        }
    }

    fn active_history_with_revision() -> (TempDir, DerivedHistoryAccess, RevisionId, ShoreEvent) {
        let revision_id = RevisionId::new(format!("rev:sha256:{}", "ab".repeat(32)));
        let object_id = ObjectId::new(format!("object:sha256:{}", "cd".repeat(32)));
        let carriers = crate::session::derived_access::support::ordered_representative_carriers(
            &captured_revision(&revision_id, &object_id, "2026-07-28T00:00:01Z"),
        );
        let (temp, access) =
            active_history_from_events(vec![review_initialized(0), carriers.initial]);
        (temp, access, revision_id, carriers.replacement)
    }

    #[test]
    fn legacy_history_refuses_a_representative_replacement_after_the_context_read() {
        let (temp, access, _revision_id, replacement) = active_history_with_revision();
        let governed = governed_append_fixture(temp.path(), &access);
        let epoch = current_checkpoint(&access).epoch;
        let before = current_checkpoint(&access).sequence;
        let config = BaseProjectionConfig::default();
        let route = access
            .history_with_hook(
                &HistoryQuery::default(),
                &HistoryPage::default(),
                &config,
                |boundary| {
                    assert_eq!(boundary, LegacyHistoryReadBoundary::ContextRead);
                    assert_eq!(
                        governed
                            .record_event_once(&replacement)
                            .expect("governed replacement append"),
                        EventWriteOutcome::Created
                    );
                    assert_eq!(current_checkpoint(&access).sequence, before + 1);
                },
            )
            .unwrap();
        match route {
            DerivedHistoryRoute::Unavailable(status) => {
                assert_eq!(status.availability, DerivedHistoryAvailability::CatchingUp);
            }
            DerivedHistoryRoute::Ready(page) => panic!(
                "a write after the context read must refuse, not serve {} entries",
                page.entries.len()
            ),
            DerivedHistoryRoute::Off | DerivedHistoryRoute::ExhaustiveSearchFallback => {
                panic!("active history should route through the derived generation")
            }
        }
        let DerivedHistoryRoute::Ready(settled) = access
            .history(&HistoryQuery::default(), &HistoryPage::default(), &config)
            .unwrap()
        else {
            panic!("settled generation should serve history");
        };
        assert_eq!(
            settled.projection_stamp,
            projection_stamp("store:test", TruthCursor::new(epoch, before + 1)).unwrap()
        );
        assert_eq!(settled.event_count, usize::try_from(before + 1).unwrap());
    }

    #[test]
    fn legacy_attention_refuses_a_write_after_the_snapshot_read() {
        let (temp, access, _revision_id, replacement) = active_history_with_revision();
        let governed = governed_append_fixture(temp.path(), &access);
        let epoch = current_checkpoint(&access).epoch;
        let before = current_checkpoint(&access).sequence;
        let route = access
            .attention_with_hook(None, |boundary| {
                if boundary != LegacyAttentionReadBoundary::SnapshotRead {
                    return;
                }
                assert_eq!(
                    governed
                        .record_event_once(&replacement)
                        .expect("governed replacement append"),
                    EventWriteOutcome::Created
                );
                assert_eq!(current_checkpoint(&access).sequence, before + 1);
            })
            .unwrap();
        match route {
            DerivedAttentionRoute::Unavailable(status) => {
                assert_eq!(status.availability, DerivedHistoryAvailability::CatchingUp);
            }
            DerivedAttentionRoute::Ready(attention) => panic!(
                "a write after the snapshot read must refuse, not serve {} items",
                attention.items.len()
            ),
            DerivedAttentionRoute::Off => {
                panic!("active attention should route through the derived generation")
            }
        }
        let DerivedAttentionRoute::Ready(settled) = access.attention(None).unwrap() else {
            panic!("settled generation should serve attention");
        };
        assert_eq!(
            settled.projection_stamp,
            projection_stamp("store:test", TruthCursor::new(epoch, before + 1)).unwrap()
        );
        assert_eq!(settled.event_count, usize::try_from(before + 1).unwrap());
    }

    #[test]
    fn legacy_attention_ready_response_derives_from_one_checkpoint() {
        let (temp, access) = active_history(2);
        let governed = governed_append_fixture(temp.path(), &access);
        let event = review_initialized(2);
        let epoch = current_checkpoint(&access).epoch;
        let before = current_checkpoint(&access).sequence;
        let route = access
            .attention_with_hook(None, |boundary| {
                if boundary != LegacyAttentionReadBoundary::HeadObserved {
                    return;
                }
                assert_eq!(
                    governed.record_event_once(&event).expect("governed append"),
                    EventWriteOutcome::Created
                );
                assert_eq!(
                    current_checkpoint(&access).sequence,
                    before + 1,
                    "fixture: append must advance the checkpoint by one"
                );
            })
            .unwrap();
        match route {
            DerivedAttentionRoute::Unavailable(status) => {
                assert_eq!(status.availability, DerivedHistoryAvailability::CatchingUp);
            }
            DerivedAttentionRoute::Ready(attention) => {
                let expected = projection_stamp(
                    "store:test",
                    TruthCursor::new(epoch, u64::try_from(attention.event_count).unwrap()),
                )
                .unwrap();
                assert_eq!(
                    attention.projection_stamp, expected,
                    "stamp and event_count must derive from one checkpoint"
                );
            }
            DerivedAttentionRoute::Off => {
                panic!("active attention should route through the derived generation")
            }
        }
    }

    #[test]
    fn unchanged_publication_reuses_the_same_current_generation_arc() {
        let (_temp, access) = active_history(1);
        let CurrentRead::Ready(first) = access.current().unwrap() else {
            panic!("published generation should be readable");
        };
        let CurrentRead::Ready(second) = access.current().unwrap() else {
            panic!("unchanged publication should remain readable");
        };

        assert!(
            Arc::ptr_eq(&first, &second),
            "unchanged reads must reuse the process-local generation lease"
        );
    }

    #[test]
    fn ready_retry_may_preserve_the_current_projection_stamp() {
        let (_temp, access) = active_history(1);
        let DerivedHistoryRoute::Ready(before) = access.freshness().unwrap() else {
            panic!("initial generation should be current");
        };
        let lifecycle = access.lifecycle().expect("test access should be active");
        let before_generation = lifecycle.published_generation_id().unwrap();

        access.restart_background_rebuild().unwrap();
        wait_for_background_rebuild(&access, "ready retry maintenance");

        let DerivedHistoryRoute::Ready(after) = access.freshness().unwrap() else {
            panic!("ready retry should preserve a current generation");
        };
        assert_eq!(after.projection_stamp, before.projection_stamp);
        assert_eq!(
            lifecycle.published_generation_id().unwrap(),
            before_generation
        );
    }

    fn unbuilt_active_history_from_events(
        events: Vec<ShoreEvent>,
    ) -> (TempDir, DerivedHistoryAccess) {
        unbuilt_active_history_in(TempDir::new().unwrap(), events)
    }

    fn unbuilt_active_history_in(
        temp: TempDir,
        events: Vec<ShoreEvent>,
    ) -> (TempDir, DerivedHistoryAccess) {
        let store = EventStore::open(temp.path());
        for event in events {
            assert_eq!(
                store.record_event_once(&event).unwrap(),
                EventWriteOutcome::Created
            );
        }
        let lifecycle = DerivedAccessLifecycle::new(
            DerivedAccessProfile::SqliteWalBodylessV1,
            temp.path(),
            "store:test",
        )
        .unwrap();
        let mode = DerivedHistoryMode::Active {
            lifecycle,
            current: Mutex::new(None),
            store_identity: "store:test".to_owned(),
            backend: StoreBackend::Local(temp.path().to_path_buf()),
        };
        let maintenance = DerivedHistoryMaintenance {
            profile: DerivedAccessProfile::SqliteWalBodylessV1,
            store_root: temp.path().to_path_buf(),
            store_identity: "store:test".to_owned(),
        };
        let access =
            DerivedHistoryAccess::from_runtime(DerivedAccessRuntime::new(mode, Some(maintenance)));
        (temp, access)
    }

    #[test]
    fn activated_change_roots_do_not_start_the_legacy_inspector_sidecar() {
        let l0_repo = TempDir::new().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(l0_repo.path())
                .status()
                .unwrap()
                .success()
        );
        let l0_resolution = resolve_store(l0_repo.path()).unwrap();
        let l0_access = DerivedHistoryAccess::resolve_for_inspector_with_profile(
            l0_repo.path(),
            DerivedAccessProfile::SqliteWalBodylessV1,
        )
        .unwrap();
        assert!(l0_access.is_active());
        l0_access
            .build(|_| DerivedHistoryControl::Continue)
            .unwrap();
        assert!(l0_resolution.store_dir().join("derived").is_dir());

        for state in [CapabilityFixtureState::M1, CapabilityFixtureState::L2] {
            let repo = TempDir::new().unwrap();
            assert!(
                std::process::Command::new("git")
                    .args(["init", "--quiet"])
                    .current_dir(repo.path())
                    .status()
                    .unwrap()
                    .success()
            );
            let resolution = resolve_store(repo.path()).unwrap();
            write_capability_fixture_for_test(resolution.backend().journal().as_ref(), state)
                .unwrap();

            let access = DerivedHistoryAccess::resolve_for_inspector_with_profile(
                repo.path(),
                DerivedAccessProfile::SqliteWalBodylessV1,
            )
            .unwrap();
            assert!(!access.is_active());
            assert_eq!(
                access.lifecycle_status().availability,
                DerivedHistoryAvailability::Absent
            );
            assert!(!resolution.store_dir().join("derived").exists());
        }
    }

    #[test]
    fn synchronous_build_cancellation_preserves_truth_and_publishes_nothing() {
        let (temp, access) =
            unbuilt_active_history_from_events((0..7).map(review_initialized).collect::<Vec<_>>());
        let mut progress_calls = 0;

        let result = access.build(|_| {
            progress_calls += 1;
            DerivedHistoryControl::Cancel
        });

        assert!(result.unwrap_err().contains("cancelled"));
        assert!(progress_calls > 0);
        assert_eq!(
            EventStore::open(temp.path()).list_events().unwrap().len(),
            7
        );
        assert_eq!(
            access.lifecycle_status().availability,
            DerivedHistoryAvailability::Absent
        );
    }

    #[test]
    fn explicit_rebuild_retries_an_unproven_authority_check() {
        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let store_root = access
            .lifecycle()
            .expect("test access is active")
            .store_root()
            .to_path_buf();
        queue_authority_check(
            &store_root,
            AuthorityCheckSite::PrePublication,
            unproven_check("NTFS journal byte work cap was exhausted", 1_048_576, 1_234),
        );

        let receipt = access
            .rebuild(|_| DerivedHistoryControl::Continue)
            .expect("one unproven authority check must not fail an explicit rebuild");

        assert!(receipt.rebuilt);
        assert_eq!(receipt.availability, DerivedHistoryAvailability::Current);
        assert_eq!(
            take_queued_authority_check(&store_root, AuthorityCheckSite::PrePublication),
            None
        );
    }

    fn wait_for_background_rebuild(access: &DerivedHistoryAccess, context: &str) {
        wait_for_background_rebuild_within(access, context, HANG_GUARD);
    }

    thread_local! {
        /// When the running test began, for a rebuild-wait timeout's
        /// `setup_ms=`. Set by `mark_test_start`.
        static TEST_STARTED: std::cell::Cell<Option<std::time::Instant>> =
            const { std::cell::Cell::new(None) };
    }

    /// Mark the running test's start, so a rebuild-wait timeout reports the
    /// setup time before its wait began (research 0060 Q3).
    fn mark_test_start() {
        TEST_STARTED.set(Some(std::time::Instant::now()));
    }

    /// Wait up to `bound` for the background worker to go idle. A timeout
    /// reports, after the worker's snapshot and timeline, evidence that
    /// separates a stuck worker from a frozen host (research 0060 Q3):
    /// - `wait_gaps=[t=… gap_ms=…]`: this thread's own poll gaps over 1 s,
    ///   each starting `t` ms after the wait began. A gap means this thread
    ///   was not scheduled either.
    /// - `disk_probe=`: a synced write's latencies over the wait.
    /// - `setup_ms=`: the test's time before the wait, after `mark_test_start`.
    fn wait_for_background_rebuild_within(
        access: &DerivedHistoryAccess,
        context: &str,
        bound: std::time::Duration,
    ) {
        const REPORTED_GAP: std::time::Duration = std::time::Duration::from_secs(1);
        let started = std::time::Instant::now();
        let deadline = started + bound;
        let setup = TEST_STARTED
            .get()
            .map(|test_started| started.duration_since(test_started));
        let mut probe = Some(DiskProbe::start(started));
        let mut gaps = Vec::new();
        let mut last_poll = started;
        while access.maintenance_in_flight() {
            let now = std::time::Instant::now();
            if now.duration_since(last_poll) > REPORTED_GAP {
                gaps.push(format!(
                    "t={} gap_ms={}",
                    last_poll.duration_since(started).as_millis(),
                    now.duration_since(last_poll).as_millis()
                ));
            }
            last_poll = now;
            access
                .runtime
                .assert_background_worker_before_deadline_with(context, started, deadline, || {
                    // Stop and join the probe before the panic. One still blocked
                    // in a syscall when the join's bound expires is detached and
                    // reported as `joined=false` instead (see `DiskProbe::stop`).
                    let probe = probe
                        .take()
                        .map_or_else(|| "none".to_owned(), DiskProbe::stop);
                    format!(
                        "wait_gaps=[{}] disk_probe={probe} setup_ms={}",
                        gaps.join(", "),
                        setup.map_or_else(
                            || "none".to_owned(),
                            |setup| setup.as_millis().to_string()
                        ),
                    )
                });
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// A small synced write every `INTERVAL` on its own thread while a
    /// rebuild wait runs. If it stalls with the worker, the host's I/O froze;
    /// if it stays fast, the dwell is the worker's own. It first writes one
    /// interval in, so a short wait does no probe I/O.
    struct DiskProbe {
        stop: Arc<std::sync::atomic::AtomicBool>,
        stats: Arc<Mutex<DiskProbeStats>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    #[derive(Default)]
    struct DiskProbeStats {
        count: usize,
        max_ms: u128,
        /// `t=<ms after the wait began> ms=<latency>` for each latency over `SLOW`.
        slow: Vec<String>,
        in_flight_since: Option<std::time::Instant>,
        first_error: Option<String>,
    }

    impl DiskProbe {
        const INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
        const SLOW: std::time::Duration = std::time::Duration::from_millis(100);

        fn start(wait_started: std::time::Instant) -> Self {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stats = Arc::new(Mutex::new(DiskProbeStats::default()));
            let handle = std::thread::Builder::new()
                .name("rebuild-wait-disk-probe".to_owned())
                .spawn({
                    let (stop, stats) = (Arc::clone(&stop), Arc::clone(&stats));
                    move || Self::run(&stop, &stats, wait_started)
                })
                .expect("spawn the rebuild wait's disk probe");
            Self {
                stop,
                stats,
                handle: Some(handle),
            }
        }

        fn run(
            stop: &std::sync::atomic::AtomicBool,
            stats: &Mutex<DiskProbeStats>,
            wait_started: std::time::Instant,
        ) {
            let mut dir: Option<TempDir> = None;
            let mut next = std::time::Instant::now() + Self::INTERVAL;
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                let now = std::time::Instant::now();
                if now < next {
                    std::thread::park_timeout(next - now);
                    continue;
                }
                next = now + Self::INTERVAL;
                stats.lock().unwrap().in_flight_since = Some(now);
                let written = (|| {
                    let dir = match &mut dir {
                        Some(dir) => dir,
                        empty => empty.insert(TempDir::new()?),
                    };
                    let path = dir.path().join("probe");
                    let mut file = std::fs::File::create(&path)?;
                    std::io::Write::write_all(&mut file, b"probe")?;
                    file.sync_all()?;
                    drop(file);
                    std::fs::remove_file(&path)
                })();
                let latency = now.elapsed();
                let mut stats = stats.lock().unwrap();
                stats.in_flight_since = None;
                stats.count += 1;
                stats.max_ms = stats.max_ms.max(latency.as_millis());
                if latency > Self::SLOW {
                    let t = now.duration_since(wait_started).as_millis();
                    stats.slow.push(format!("t={t} ms={}", latency.as_millis()));
                }
                if let Err(error) = written {
                    stats.first_error.get_or_insert_with(|| error.to_string());
                }
            }
        }

        /// Stop and join the probe within `HANG_GUARD`, then summarize it as
        /// `max_ms=…,count=…,slow=[…],joined=…`. The join cannot be
        /// guaranteed: a probe still blocked in a syscall when the bound
        /// expires is detached and reports `joined=false,in_flight_ms=…`.
        /// Told to stop, it starts no new write cycle, but it outlives the
        /// panic until the blocked call returns (it then finishes that cycle,
        /// removes its directory and exits) or the process exits.
        fn stop(mut self) -> String {
            let joined = self.stop_and_join();
            let stats = self.stats.lock().unwrap();
            let mut summary = format!(
                "max_ms={},count={},slow=[{}],joined={joined}",
                stats.max_ms,
                stats.count,
                stats.slow.join(", ")
            );
            if let Some(since) = stats.in_flight_since {
                summary.push_str(&format!(",in_flight_ms={}", since.elapsed().as_millis()));
            }
            if let Some(error) = &stats.first_error {
                summary.push_str(&format!(",first_error={error}"));
            }
            summary
        }

        fn stop_and_join(&mut self) -> bool {
            let Some(handle) = self.handle.take() else {
                return true;
            };
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            handle.thread().unpark();
            let deadline = std::time::Instant::now() + HANG_GUARD;
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            handle.is_finished() && handle.join().is_ok()
        }
    }

    impl Drop for DiskProbe {
        fn drop(&mut self) {
            self.stop_and_join();
        }
    }

    fn wait_for_current_generation(access: &DerivedHistoryAccess, context: &str) {
        let deadline = std::time::Instant::now() + HANG_GUARD;
        loop {
            match access.current().unwrap() {
                CurrentRead::Ready(_) => return,
                CurrentRead::Unavailable(status) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "{context} did not recover: {status:?}"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    }

    fn wait_for_worker_stage(access: &DerivedHistoryAccess, stage: &str, context: &str) {
        let started = std::time::Instant::now();
        let deadline = started + HANG_GUARD;
        while access.runtime.background_worker_stage() != stage {
            assert!(
                access.maintenance_in_flight(),
                "{context}: the worker returned before reaching {stage}: {:?}",
                access.lifecycle_status()
            );
            access
                .runtime
                .assert_background_worker_before_deadline(context, started, deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Make promotion into `generations/` fail until the returned directory's
    /// permissions are restored, or `None` when permissions are not enforced.
    #[cfg(unix)]
    fn deny_generation_promotion(access: &DerivedHistoryAccess) -> Option<PathBuf> {
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            return None;
        }
        let paths = access.lifecycle().expect("test access is active").paths();
        paths.ensure_scaffold().unwrap();
        let generations = paths.root().join("generations");
        std::fs::set_permissions(&generations, std::fs::Permissions::from_mode(0o500)).unwrap();
        Some(generations)
    }

    #[cfg(unix)]
    fn allow_generation_promotion(generations: &Path) {
        use std::os::unix::fs::PermissionsExt;

        std::fs::set_permissions(generations, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// #769: the status document names the change check, the recorded versus
    /// observed authority, and the recovery, only when the verdict was proven.
    #[test]
    fn rebuild_required_lifecycle_status_serializes_the_authority_gap() {
        let mut status = DerivedHistoryLifecycleStatus {
            reason: None,
            active: true,
            availability: DerivedHistoryAvailability::RebuildRequired,
            namespace: DerivedHistoryNamespace::Stable,
            generation_id: Some("g-stale".to_owned()),
            phase: None,
            completed_events: None,
            total_events: None,
            completed_bytes: None,
            elapsed_milliseconds: None,
            eta_milliseconds: None,
            detail: Some(
                "authoritative truth freshness is Changed via compare native directory observations"
                    .to_owned(),
            ),
            rebuild_in_flight: false,
            rebuild_paused: false,
            authority_gap: Some(map_authority_gap(AuthorityGap {
                mechanism: "compare native directory observations".to_owned(),
                verdict: crate::session::store::backend::JournalChangeVerdict::Changed,
                recorded_head: TruthCursor::new(1, 7),
                recorded_authority: "a".repeat(64),
                observed_authority: "b".repeat(64),
            })),
            writer_diagnostics: vec![ProjectionDiagnostic {
                code: "derived_access_generation_unavailable".to_owned(),
                message: "process-local".to_owned(),
            }],
            conflict_paths: None,
        };
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(
            json["authorityGap"],
            serde_json::json!({
                "mechanism": "compare native directory observations",
                "verdict": "changed",
                "recordedHead": {"epoch": 1, "sequence": 7},
                "recordedAuthority": "a".repeat(64),
                "observedAuthority": "b".repeat(64),
            })
        );
        assert!(
            json.get("writerDiagnostics").is_none(),
            "writer diagnostics ride the document envelope, not the body: {json}"
        );

        status.authority_gap = None;
        let json = serde_json::to_value(&status).unwrap();
        assert!(json.get("authorityGap").is_none(), "{json}");
    }

    #[test]
    fn unavailable_route_never_serializes_lifecycle_current() {
        let status = unavailable_lifecycle_status(
            super::super::lifecycle::LifecycleStatus {
                availability: DerivedAccessAvailability::Current,
                generation_id: Some("g-current".to_owned()),
                phase: None,
                completed: None,
                total: None,
                bytes_processed: None,
                elapsed_ms: None,
                estimated_remaining_ms: None,
                detail: None,
                recovery_deferred: false,
                transient_failure: false,
                journal_unavailable: None,
                authority_gap: None,
            },
            "publication handoff requires a retry",
        );

        assert_eq!(status.availability, DerivedHistoryAvailability::Unavailable);
        assert_eq!(
            status.detail.as_deref(),
            Some("publication handoff requires a retry")
        );
    }

    #[test]
    fn active_access_bootstraps_an_absent_generation_in_the_background() {
        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        assert!(matches!(
            access.current().unwrap(),
            CurrentRead::Unavailable(DerivedHistoryStatus {
                availability: DerivedHistoryAvailability::Absent,
                ..
            })
        ));

        access.start_background_rebuild().unwrap();

        let deadline = std::time::Instant::now() + HANG_GUARD;
        loop {
            match access.current().unwrap() {
                CurrentRead::Ready(_) => break,
                CurrentRead::Unavailable(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                CurrentRead::Unavailable(status) => {
                    panic!("background bootstrap did not publish: {status:?}");
                }
            }
        }
    }

    #[test]
    fn background_rebuild_reserves_propagates_and_completes_one_child_scope() {
        use crate::bench_support::longitudinal::{
            InteractionActorV1, InteractionScopeCoverageV1, LongitudinalCountingScopeV1,
        };

        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let counting = LongitudinalCountingScopeV1::new("9".repeat(64)).unwrap();
        counting.record_execution_actor_once(InteractionActorV1::RequestReader);
        let _scope = counting.enter();

        access.start_background_rebuild().unwrap();
        wait_for_background_rebuild(&access, "interaction background rebuild");

        let snapshot = counting.snapshot();
        assert_eq!(
            snapshot.child_reservations,
            vec![(0, InteractionActorV1::BackgroundRebuild)]
        );
        assert_eq!(snapshot.child_terminals.len(), 1);
        assert_eq!(snapshot.child_terminals[0].ordinal, 0);
        assert_eq!(
            snapshot.child_terminals[0].actor,
            InteractionActorV1::BackgroundRebuild
        );
        assert_eq!(
            snapshot.child_terminals[0].coverage,
            InteractionScopeCoverageV1::Complete
        );
        assert!(!snapshot.derived_access_phases.is_empty());
        assert!(
            snapshot
                .derived_access_phases
                .iter()
                .all(|sample| { sample.actor == Some(InteractionActorV1::BackgroundRebuild) })
        );
    }

    #[test]
    fn synchronous_build_attributes_existing_work_to_explicit_recovery() {
        use crate::bench_support::longitudinal::{InteractionActorV1, LongitudinalCountingScopeV1};

        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let counting = LongitudinalCountingScopeV1::new("a".repeat(64)).unwrap();
        counting.record_execution_actor_once(InteractionActorV1::RequestReader);
        let _scope = counting.enter();

        access
            .build(|_| DerivedHistoryControl::Continue)
            .expect("explicit build");

        let snapshot = counting.snapshot();
        assert!(!snapshot.derived_access_phases.is_empty());
        assert!(
            snapshot
                .derived_access_phases
                .iter()
                .all(|sample| { sample.actor == Some(InteractionActorV1::ExplicitRecovery) })
        );
        assert!(!snapshot.lock_facts.is_empty());
        assert!(
            snapshot
                .lock_facts
                .iter()
                .all(|fact| fact.actor == InteractionActorV1::ExplicitRecovery)
        );
    }

    #[test]
    fn activated_store_without_a_current_generation_only_schedules_maintenance() {
        let temp = TempDir::new().unwrap();
        let backend = StoreBackend::Local(temp.path().to_path_buf());
        write_capability_fixture_for_test(backend.journal().as_ref(), CapabilityFixtureState::L2)
            .unwrap();
        let lifecycle = DerivedAccessLifecycle::new(
            DerivedAccessProfile::SqliteWalBodylessV1,
            temp.path(),
            "store:test",
        )
        .unwrap();
        let scope =
            crate::bench_support::longitudinal::LongitudinalCountingScopeV1::new("b".repeat(64))
                .unwrap();
        let guard = scope.enter();
        assert!(lifecycle.change_capability_activated().unwrap());
        drop(guard);
        let counters = scope.snapshot().counters;
        assert_eq!(counters.directory_entries_walked, 0);
        assert_eq!(counters.carrier_opens, 0);
        assert_eq!(counters.event_folds, 0);
        lifecycle.paths().ensure_scaffold().unwrap();
        let rebuild_lease = lifecycle.paths().try_rebuild_lease().unwrap();
        let access = DerivedHistoryAccess::from_mode(DerivedHistoryMode::Active {
            lifecycle: lifecycle.clone(),
            current: Mutex::new(None),
            store_identity: "store:test".to_owned(),
            backend,
        });

        let interaction =
            crate::bench_support::longitudinal::LongitudinalCountingScopeV1::new("e".repeat(64))
                .unwrap();
        interaction.record_execution_actor_once(
            crate::bench_support::longitudinal::InteractionActorV1::RequestReader,
        );
        let interaction_guard = interaction.enter();
        assert!(matches!(
            access.current().unwrap(),
            CurrentRead::Unavailable(_)
        ));
        wait_for_background_rebuild(&access, "activated cold-store maintenance");
        drop(interaction_guard);
        let interaction_snapshot = interaction.snapshot();
        assert_eq!(
            interaction_snapshot.child_reservations,
            vec![(
                0,
                crate::bench_support::longitudinal::InteractionActorV1::BackgroundMaintenance
            )]
        );
        assert_eq!(interaction_snapshot.child_terminals.len(), 1);
        assert_eq!(
            interaction_snapshot.child_terminals[0].coverage,
            crate::bench_support::longitudinal::InteractionScopeCoverageV1::Complete
        );
        assert!(
            interaction_snapshot
                .derived_access_phases
                .iter()
                .all(|sample| {
                    sample.actor
                == Some(
                    crate::bench_support::longitudinal::InteractionActorV1::BackgroundMaintenance,
                )
                })
        );
        assert!(interaction_snapshot.lock_facts.iter().all(|fact| {
            fact.actor
                == crate::bench_support::longitudinal::InteractionActorV1::BackgroundMaintenance
        }));
        assert_eq!(lifecycle.published_generation_id().unwrap(), None);
        assert!(!access.rebuild_in_flight());
        drop(rebuild_lease);
    }

    #[test]
    fn activated_store_reader_error_does_not_replace_the_current_generation() {
        use crate::session::derived_access::semantic::change::CHANGE_READER_PROFILE_RESOURCE_V3;

        let temp = TempDir::new().unwrap();
        let backend = StoreBackend::Local(temp.path().to_path_buf());
        write_capability_fixture_for_test(backend.journal().as_ref(), CapabilityFixtureState::L2)
            .unwrap();
        let lifecycle = DerivedAccessLifecycle::new(
            DerivedAccessProfile::SqliteWalBodylessV1,
            temp.path(),
            "store:test",
        )
        .unwrap();
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let generation_id = lifecycle
            .published_generation_id()
            .unwrap()
            .expect("explicit setup rebuild publishes a generation");
        std::fs::remove_file(
            lifecycle
                .paths()
                .generation(&generation_id)
                .join(CHANGE_READER_PROFILE_RESOURCE_V3),
        )
        .unwrap();
        let rebuild_lease = lifecycle.paths().try_rebuild_lease().unwrap();
        let access = DerivedHistoryAccess::from_mode(DerivedHistoryMode::Active {
            lifecycle: lifecycle.clone(),
            current: Mutex::new(None),
            store_identity: "store:test".to_owned(),
            backend,
        });

        assert!(matches!(
            access.current().unwrap(),
            CurrentRead::Unavailable(DerivedHistoryStatus {
                availability: DerivedHistoryAvailability::RebuildRequired,
                ..
            })
        ));
        wait_for_background_rebuild(&access, "activated reader-error maintenance");
        assert_eq!(
            lifecycle.published_generation_id().unwrap().as_deref(),
            Some(generation_id.as_str())
        );
        assert!(!access.rebuild_in_flight());
        drop(rebuild_lease);

        access.restart_background_rebuild().unwrap();
        assert!(
            access.rebuild_in_flight(),
            "explicit retry reports rebuild admission during confirmation"
        );
        wait_for_background_rebuild(&access, "explicit activated-store retry");
        assert_ne!(
            lifecycle.published_generation_id().unwrap().as_deref(),
            Some(generation_id.as_str()),
            "an explicit retry remains authorized to replace the invalid generation"
        );
        assert!(matches!(access.current().unwrap(), CurrentRead::Ready(_)));
    }

    #[test]
    fn request_reader_reports_quarantine_class_without_renaming_and_still_requests_maintenance() {
        let (_temp, access) = active_history(1);
        access.pause_background_worker_for_test();
        let lifecycle = access.lifecycle().expect("test access is active");
        let generation_id = lifecycle
            .published_generation_id()
            .unwrap()
            .expect("setup rebuild publishes a generation");
        std::fs::write(
            lifecycle
                .paths()
                .generation(&generation_id)
                .join("cursor.sqlite3"),
            b"not sqlite",
        )
        .unwrap();

        let read = access.current().unwrap();

        assert!(
            matches!(
                read,
                CurrentRead::Unavailable(DerivedHistoryStatus {
                    availability: DerivedHistoryAvailability::Quarantined,
                    ..
                })
            ),
            "reader must classify without recovering"
        );
        assert!(
            lifecycle.paths().root().exists(),
            "a request reader must not move the derived root aside"
        );
        assert!(
            access.maintenance_in_flight(),
            "the reader still requests the existing background worker"
        );
    }

    #[test]
    fn observe_serving_current_starts_no_worker_and_installs_no_reader() {
        let (_temp, access) = active_history(1);

        assert!(access.observe_serving_current());
        assert!(
            !access.maintenance_in_flight(),
            "observation must not start the worker"
        );
        assert!(
            access.runtime_cached_current_is_none(),
            "observation must not install a reader"
        );
    }

    #[test]
    fn observe_serving_current_is_false_and_side_effect_free_when_absent_or_corrupt() {
        let (_temp, absent) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let absent_root = absent
            .lifecycle()
            .expect("test access is active")
            .paths()
            .root()
            .to_path_buf();
        assert!(!absent.observe_serving_current());
        assert!(
            !absent_root.exists(),
            "observation must not create the root"
        );
        assert!(!absent.maintenance_in_flight());

        let (_temp, corrupt) = active_history(1);
        let lifecycle = corrupt.lifecycle().expect("test access is active");
        let generation_id = lifecycle
            .published_generation_id()
            .unwrap()
            .expect("setup rebuild publishes a generation");
        std::fs::write(
            lifecycle
                .paths()
                .generation(&generation_id)
                .join("cursor.sqlite3"),
            b"not sqlite",
        )
        .unwrap();
        assert!(!corrupt.observe_serving_current());
        assert!(
            lifecycle.paths().root().exists(),
            "observation must not move the root aside"
        );
        assert!(!corrupt.maintenance_in_flight());
        assert_eq!(
            corrupt.lifecycle_status().availability,
            DerivedHistoryAvailability::Quarantined
        );
    }

    #[test]
    fn observe_serving_current_reads_the_old_generation_during_replacement_staging() {
        let (_temp, access) = active_history(1);
        let lifecycle = access.lifecycle().expect("test access is active").clone();
        lifecycle.paths().ensure_scaffold().unwrap();
        let (_, generation_id) = lifecycle.paths().next_generation().unwrap();
        std::fs::create_dir_all(lifecycle.paths().staging(&generation_id)).unwrap();
        lifecycle
            .paths()
            .record_progress(
                &generation_id,
                GenerationProgress::new(
                    GenerationProgressPhase::CursorPopulation,
                    0,
                    1,
                    0,
                    0,
                    None,
                ),
            )
            .unwrap();

        assert_eq!(
            access.lifecycle_status().availability,
            DerivedHistoryAvailability::Bootstrapping
        );
        assert!(
            access.observe_serving_current(),
            "the still-published old generation is readable during staging"
        );
        assert!(access.runtime_cached_current_is_none());
        assert!(!access.maintenance_in_flight());
        assert!(lifecycle.paths().root().exists());
    }

    #[test]
    fn active_access_joins_a_contended_background_rebuild_without_restart() {
        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let lifecycle = access.lifecycle().expect("test access is active");
        let rebuild_lease = lifecycle.paths().try_rebuild_lease().unwrap();

        access.start_background_rebuild().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(rebuild_lease);

        let deadline = std::time::Instant::now() + HANG_GUARD;
        loop {
            match access.current().unwrap() {
                CurrentRead::Ready(_) => break,
                CurrentRead::Unavailable(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                CurrentRead::Unavailable(status) => {
                    panic!("contended background bootstrap did not publish: {status:?}");
                }
            }
        }
    }

    #[test]
    fn lifecycle_status_maps_staging_progress_before_a_generation_is_current() {
        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let lifecycle = access.lifecycle().expect("test access is active");
        lifecycle.paths().ensure_scaffold().unwrap();
        let (_, generation_id) = lifecycle.paths().next_generation().unwrap();
        std::fs::create_dir_all(lifecycle.paths().staging(&generation_id)).unwrap();
        lifecycle
            .paths()
            .record_progress(
                &generation_id,
                GenerationProgress::new(
                    GenerationProgressPhase::ProjectionPopulation,
                    256,
                    512,
                    4096,
                    250,
                    Some(350),
                ),
            )
            .unwrap();
        assert!(lifecycle.paths().root().is_dir());
        assert!(lifecycle.paths().staging_progress().unwrap().is_some());

        let status = access.lifecycle_status();
        assert!(status.active);
        assert_eq!(
            status.availability,
            DerivedHistoryAvailability::Bootstrapping
        );
        assert_eq!(
            status.phase,
            Some(DerivedHistoryProgressPhase::ProjectionPopulation)
        );
        assert_eq!(status.completed_events, Some(256));
        assert_eq!(status.total_events, Some(512));
        assert_eq!(status.completed_bytes, Some(4096));
        assert_eq!(status.elapsed_milliseconds, Some(250));
        assert_eq!(status.eta_milliseconds, Some(350));
    }

    #[test]
    fn valid_old_generation_serves_during_replacement_but_stamp_drift_fails_closed() {
        let (temp, access) = active_history(1);
        let lifecycle = access.lifecycle().expect("test access is active").clone();
        lifecycle.paths().ensure_scaffold().unwrap();
        let (_, generation_id) = lifecycle.paths().next_generation().unwrap();
        std::fs::create_dir_all(lifecycle.paths().staging(&generation_id)).unwrap();
        lifecycle
            .paths()
            .record_progress(
                &generation_id,
                GenerationProgress::new(
                    GenerationProgressPhase::CursorPopulation,
                    0,
                    1,
                    0,
                    0,
                    None,
                ),
            )
            .unwrap();

        assert_eq!(
            access.lifecycle_status().availability,
            DerivedHistoryAvailability::Bootstrapping
        );
        assert!(
            access.observe_serving_current(),
            "unchanged old current remains readable"
        );

        let rebuild_lease = lifecycle.paths().try_rebuild_lease().unwrap();
        EventStore::open(temp.path())
            .record_event_once(&review_initialized(2))
            .unwrap();
        assert!(
            !access.observe_serving_current(),
            "authority drift invalidates the old generation"
        );
        access.cancel_background_rebuild().unwrap();
        drop(rebuild_lease);
    }

    #[test]
    fn cancellation_joins_a_contended_worker_and_retry_can_publish() {
        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let lifecycle = access.lifecycle().expect("test access is active").clone();
        let rebuild_lease = lifecycle.paths().try_rebuild_lease().unwrap();
        for _ in 0..100 {
            access.restart_background_rebuild().unwrap();
            assert!(access.maintenance_in_flight());
            assert!(access.rebuild_in_flight());

            access.cancel_background_rebuild().unwrap();
            assert!(!access.maintenance_in_flight());
            assert!(!access.rebuild_in_flight());
            assert!(access.rebuild_worker_joined());
            assert!(matches!(
                access.current().unwrap(),
                CurrentRead::Unavailable(_)
            ));
            assert!(
                !access.maintenance_in_flight(),
                "status/read discovery must honor explicit cancellation"
            );
        }

        drop(rebuild_lease);
        access.restart_background_rebuild().unwrap();
        wait_for_background_rebuild(&access, "retry after cancellation");
        assert!(access.observe_serving_current());
    }

    #[test]
    fn dropping_access_cancels_and_joins_a_contended_worker() {
        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let lifecycle = access.lifecycle().expect("test access is active").clone();
        let _rebuild_lease = lifecycle.paths().try_rebuild_lease().unwrap();
        access.start_background_rebuild().unwrap();

        spawn_bounded(move || drop(access)).wait(
            "drop waited behind the held rebuild lease: \
             drop interrupts retry sleep and joins promptly",
        );
    }

    #[test]
    fn cancellation_does_not_wait_for_a_busy_derived_writer() {
        let (temp, access) = active_history(1);
        EventStore::open(temp.path())
            .record_event_once(&review_initialized(2))
            .unwrap();
        let _writer_lock = StoreWriterLock::acquire(temp.path()).unwrap();

        access.restart_background_rebuild().unwrap();
        // Cancel only once the worker is confirming writer idleness against the
        // held lock, so the cancellation interrupts that confirmation.
        let deadline = std::time::Instant::now() + HANG_GUARD;
        loop {
            let stage = access.runtime.background_worker_stage();
            if matches!(stage, "rebuild_confirmation" | "waiting_for_writer") {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the worker did not reach writer-busy confirmation within {HANG_GUARD:?}; last stage: {stage}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(access.maintenance_in_flight());

        let (result, access) = spawn_bounded(move || {
            let result = access.cancel_background_rebuild();
            (result, access)
        })
        .wait(
            "cancel waited behind the held writer lock: \
             cancel must interrupt writer-busy confirmation without waiting for the writer",
        );
        result.unwrap();
        assert!(!access.maintenance_in_flight());
        assert!(access.rebuild_worker_joined());
    }

    #[test]
    fn absent_generation_cancellation_does_not_wait_for_a_busy_derived_writer() {
        let (temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let _writer_lock = StoreWriterLock::acquire(temp.path()).unwrap();

        access.start_background_rebuild().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(access.maintenance_in_flight());

        let (result, access) = spawn_bounded(move || {
            let result = access.cancel_background_rebuild();
            (result, access)
        })
        .wait(
            "cancel waited behind the held writer lock: \
             cancel must not wait for bootstrap writer admission",
        );
        result.unwrap();
        assert!(!access.maintenance_in_flight());
        assert!(access.rebuild_worker_joined());
    }

    #[test]
    fn automatic_l0_worker_cannot_publish_after_activation() {
        let (temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let lifecycle = access.lifecycle().expect("test access is active").clone();
        let authority = StoreAuthorityLock::acquire(temp.path()).unwrap();

        access.start_background_rebuild().unwrap();
        let backend = StoreBackend::Local(temp.path().to_path_buf());
        write_capability_fixture_for_test(backend.journal().as_ref(), CapabilityFixtureState::L2)
            .unwrap();
        drop(authority);

        wait_for_background_rebuild(&access, "activation-interlocked automatic rebuild");
        assert_eq!(lifecycle.published_generation_id().unwrap(), None);
        assert!(!access.observe_serving_current());
    }

    fn review_initialized(index: usize) -> ShoreEvent {
        let journal_id = JournalId::new(format!("journal:history:{index}"));
        ShoreEvent::new(
            EventType::ReviewInitialized,
            ReviewInitializedPayload::idempotency_key(&journal_id),
            EventTarget::for_journal(journal_id),
            Writer::shore_local("test"),
            ReviewInitializedPayload {},
            format!("2026-07-28T00:00:{index:02}Z"),
        )
        .unwrap()
    }

    fn captured_revision(
        revision_id: &RevisionId,
        object_id: &ObjectId,
        occurred_at: &str,
    ) -> ShoreEvent {
        ShoreEvent::new(
            EventType::WorkObjectProposed,
            format!("capture:{}", revision_id.as_str()),
            EventTarget::for_revision(JournalId::new("journal:history"), revision_id.clone(), None)
                .unwrap(),
            Writer::shore_local("test"),
            WorkObjectProposedPayload {
                engagement_id: EngagementId::new(format!("engagement:sha256:{}", "11".repeat(32))),
                work_object: WorkObjectProposal::Revision {
                    revision: Revision {
                        id: revision_id.clone(),
                        object_id: object_id.clone(),
                        git_provenance: None,
                    },
                    summary: None,
                    object_artifact_content_hash: format!("sha256:{}", "22".repeat(32)),
                    supersedes: Vec::new(),
                },
            },
            occurred_at,
        )
        .unwrap()
    }

    fn observation(revision_id: &RevisionId, track: &str, occurred_at: &str) -> ShoreEvent {
        ShoreEvent::new(
            EventType::ReviewObservationRecorded,
            format!("observation:{track}:{occurred_at}"),
            EventTarget::for_revision(
                JournalId::new("journal:history"),
                revision_id.clone(),
                Some(TrackId::new(track)),
            )
            .unwrap(),
            Writer::shore_local("test"),
            ReviewObservationRecordedPayload {
                observation_id: ObservationId::new(format!("obs:sha256:{}", "33".repeat(32))),
                target: ReviewTargetRef::Revision {
                    revision_id: revision_id.clone(),
                },
                title: "selected observation".to_owned(),
                body: None,
                body_content_type: Default::default(),
                body_artifact_path: None,
                body_byte_size: None,
                body_content_hash: None,
                tags: vec!["Issue:158".to_owned()],
                confidence: None,
                supersedes_observation_ids: Vec::new(),
                responds_to_observation_ids: Vec::new(),
            },
            occurred_at,
        )
        .unwrap()
    }

    #[test]
    fn projection_stamp_binds_store_profile_schema_epoch_and_sequence() {
        let base = projection_stamp("store:one", TruthCursor::new(3, 8)).unwrap();

        assert_eq!(
            base,
            "sha256:582d8e32c6d3b3c04e5b21a7a92de8e0b41d6233c40d26c4b381c1f0f2dad8a8"
        );
        assert_eq!(
            base,
            projection_stamp("store:one", TruthCursor::new(3, 8)).unwrap()
        );
        assert_ne!(
            base,
            projection_stamp("store:two", TruthCursor::new(3, 8)).unwrap()
        );
        assert_ne!(
            base,
            projection_stamp("store:one", TruthCursor::new(4, 8)).unwrap()
        );
        assert_ne!(
            base,
            projection_stamp("store:one", TruthCursor::new(3, 9)).unwrap()
        );
    }

    #[test]
    fn selected_support_includes_validation_log_artifact_hashes() {
        let mut event = review_initialized(1);
        event.payload = serde_json::json!({
            "summaryContentHash": "sha256:summary",
            "logArtifactContentHashes": ["sha256:log-a", "sha256:log-b"],
        });

        assert_eq!(
            crate::session::workflow::selected_support_content_hashes(&[event])
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            vec![
                "sha256:log-a".to_owned(),
                "sha256:log-b".to_owned(),
                "sha256:summary".to_owned(),
            ]
        );
    }

    #[test]
    fn selected_support_stays_within_the_portable_sqlite_variable_limit() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE locator_event_text (
                     sequence INTEGER NOT NULL,
                     event_id TEXT NOT NULL,
                     event_type TEXT NOT NULL,
                     epoch INTEGER NOT NULL
                 );
                 CREATE TABLE semantic_event_fact_text (
                     sequence INTEGER NOT NULL,
                     content_hash TEXT
                 );
                 CREATE TABLE product_history_signature (
                     sequence INTEGER NOT NULL,
                     target_event_id TEXT NOT NULL
                 );",
            )
            .unwrap();
        connection
            .set_limit(Limit::SQLITE_LIMIT_VARIABLE_NUMBER, 999)
            .unwrap();

        let selected = (0..1_100)
            .map(|index| {
                let mut event = review_initialized(index);
                event.payload = serde_json::json!({
                    "summaryContentHash": format!("sha256:summary-{index:04}")
                });
                event
            })
            .collect::<Vec<_>>();
        let removed_hash = "sha256:summary-1099";
        connection
            .execute(
                "INSERT INTO locator_event_text
                     (sequence, event_id, event_type, epoch)
                 VALUES (1, 'event:removed', 'artifact_removed', 0)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO semantic_event_fact_text (sequence, content_hash)
                 VALUES (1, ?1)",
                [removed_hash],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO locator_event_text
                     (sequence, event_id, event_type, epoch)
                 VALUES (2, 'event:signature', 'event_signature_recorded', 0)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO product_history_signature (sequence, target_event_id)
                 VALUES (2, ?1)",
                ["event:removed"],
            )
            .unwrap();

        assert_eq!(
            support_event_ids(&connection, &selected, TruthCursor::new(0, 2)).unwrap(),
            vec!["event:removed".to_owned(), "event:signature".to_owned()]
        );
    }

    #[test]
    fn selected_support_uses_indexed_semantic_content_for_nested_payloads() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE locator_event_text (
                     sequence INTEGER NOT NULL,
                     event_id TEXT NOT NULL,
                     event_type TEXT NOT NULL,
                     epoch INTEGER NOT NULL
                 );
                 CREATE TABLE semantic_event_fact_text (
                     sequence INTEGER NOT NULL,
                     content_hash TEXT
                 );
                 CREATE TABLE product_history_signature (
                     sequence INTEGER NOT NULL,
                     target_event_id TEXT NOT NULL
                 );",
            )
            .unwrap();
        let selected = review_initialized(1);
        let selected_id = selected.event_id.as_str();
        let removed_hash = "sha256:nested-object-content";
        connection
            .execute(
                "INSERT INTO locator_event_text
                     (sequence, event_id, event_type, epoch)
                 VALUES (1, ?1, 'work_object_proposed', 0)",
                [selected_id],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO semantic_event_fact_text (sequence, content_hash)
                 VALUES (1, ?1)",
                [removed_hash],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO locator_event_text
                     (sequence, event_id, event_type, epoch)
                 VALUES (2, 'event:removed', 'artifact_removed', 0)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO semantic_event_fact_text (sequence, content_hash)
                 VALUES (2, ?1)",
                [removed_hash],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO locator_event_text
                     (sequence, event_id, event_type, epoch)
                 VALUES (3, 'event:signature', 'event_signature_recorded', 0)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO product_history_signature (sequence, target_event_id)
                 VALUES (3, 'event:removed')",
                [],
            )
            .unwrap();

        assert_eq!(
            support_event_ids(&connection, &[selected], TruthCursor::new(0, 3)).unwrap(),
            vec!["event:removed".to_owned(), "event:signature".to_owned()]
        );
    }

    #[test]
    fn active_history_pages_hydrate_only_selected_authoritative_carriers() {
        assert_history_hydrates_only_selected_carriers(false);
    }

    #[cfg(windows)]
    #[test]
    fn active_history_pages_keep_selected_reads_bounded_after_unrelated_ntfs_churn() {
        assert_history_hydrates_only_selected_carriers(true);
    }

    fn assert_history_hydrates_only_selected_carriers(unrelated_volume_churn: bool) {
        let (temp, access) = active_history(7);
        if unrelated_volume_churn {
            std::fs::write(temp.path().join("unrelated-to-events.bin"), b"volume churn").unwrap();
        }
        let scope =
            crate::bench_support::longitudinal::LongitudinalCountingScopeV1::new("a".repeat(64))
                .unwrap();
        let _guard = scope.enter();
        let result = access
            .history(
                &HistoryQuery {
                    order: HistoryOrder::Desc,
                    ..HistoryQuery::default()
                },
                &HistoryPage {
                    limit: Some(2),
                    ..HistoryPage::default()
                },
                &BaseProjectionConfig::default(),
            )
            .unwrap();
        let DerivedHistoryRoute::Ready(page) = result else {
            panic!("active history should be current");
        };

        assert_eq!(page.event_count, 7);
        assert_eq!(page.match_count, 7);
        assert_eq!(page.entries.len(), 2);
        assert!(page.entries[0].occurred_at > page.entries[1].occurred_at);
        assert_eq!(page.facets.get("review_initialized"), Some(&7));
        let counters = scope.snapshot();
        let (selected_opens, safety_opens, absent_probes, present_probes) =
            scope.carrier_open_classification();
        assert_eq!(selected_opens, 2, "only the two selected events are opened");
        // Lifecycle refresh and cold open each probe the enrollment fence.
        // A stable NTFS continuation may additionally admit maintenance, whose
        // worker lifecycle probes the same fence on this counted caller.
        assert!(
            (2..=3).contains(&safety_opens),
            "safety opens: {safety_opens}"
        );
        assert_eq!(absent_probes, safety_opens, "every safety probe completed");
        assert_eq!(present_probes, 0, "this fixture is not enrolled");
        assert_eq!(
            counters.counters.carrier_opens,
            selected_opens + safety_opens,
            "all physical opens must be classified"
        );
        assert_eq!(counters.counters.event_decodes, 2);
        assert_eq!(counters.counters.directory_entries_walked, 0);
        assert_eq!(
            counters
                .capacity_ownership
                .retained_hydrated_history_entries,
            2
        );
        assert_eq!(
            counters.capacity_ownership.retained_search_record_strings,
            0
        );
    }

    #[test]
    fn explicit_search_is_the_only_exhaustive_history_fallback() {
        let (_temp, access) = active_history(1);
        let result = access
            .history(
                &HistoryQuery {
                    q: "body text".to_owned(),
                    ..HistoryQuery::default()
                },
                &HistoryPage::default(),
                &BaseProjectionConfig::default(),
            )
            .unwrap();

        assert!(matches!(
            result,
            DerivedHistoryRoute::ExhaustiveSearchFallback
        ));
    }

    #[test]
    fn out_of_band_truth_append_rebuilds_without_restarting_the_reader() {
        let (temp, access) = active_history(1);
        assert!(matches!(
            access.freshness().unwrap(),
            DerivedHistoryRoute::Ready(_)
        ));
        EventStore::open(temp.path())
            .record_event_once(&review_initialized(2))
            .unwrap();

        let DerivedHistoryRoute::Unavailable(status) = access.freshness().unwrap() else {
            panic!("legacy truth append must not serve stale derived state");
        };
        assert_eq!(
            status.availability,
            DerivedHistoryAvailability::RebuildRequired
        );

        let deadline = std::time::Instant::now() + HANG_GUARD;
        loop {
            match access.freshness().unwrap() {
                DerivedHistoryRoute::Ready(freshness) => {
                    assert_eq!(freshness.event_count, 2);
                    break;
                }
                DerivedHistoryRoute::Unavailable(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                DerivedHistoryRoute::Unavailable(status) => {
                    panic!("out-of-band append did not rebuild: {status:?}");
                }
                DerivedHistoryRoute::Off | DerivedHistoryRoute::ExhaustiveSearchFallback => {
                    panic!("active freshness returned the wrong route");
                }
            }
        }
    }

    /// The rebuild wait's timeout reports the worker's timeline, its own poll
    /// gaps, the disk probe and the setup time, and joins the probe first.
    #[test]
    fn background_rebuild_timeout_reports_timeline_gaps_and_disk_probe() {
        mark_test_start();
        let (_temp, access) = active_history(1);
        access.pause_background_worker_for_test();
        access.start_background_rebuild().unwrap();
        wait_for_worker_stage(&access, "test_gate", "gated timeout worker");

        let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            wait_for_background_rebuild_within(
                &access,
                "gated timeout",
                std::time::Duration::from_millis(300),
            );
        }))
        .expect_err("a worker parked at the test gate must time the wait out");
        let message = failure.downcast_ref::<String>().expect("formatted panic");

        assert!(
            message.starts_with("gated timeout worker did not finish; wait_elapsed="),
            "{message}"
        );
        for field in [
            "; stage=test_gate rebuild_retry_count=0 ",
            " timeline=[t=",
            " stage=spawn_pending phase=none progress=none boundary=none, t=",
            " stage=test_gate phase=none progress=none boundary=none] wait_start_t=",
            " wait_gaps=[",
            " disk_probe=max_ms=",
            ",joined=true",
            " setup_ms=",
        ] {
            assert!(message.contains(field), "missing {field:?} in {message}");
        }
        assert!(!message.contains("setup_ms=none"), "{message}");
    }

    #[test]
    fn invalid_publication_is_typed_unavailable_instead_of_failing_the_reader() {
        mark_test_start();
        let (_temp, access) = active_history(1);
        let lifecycle = access.lifecycle().expect("test access is active");
        let publications = lifecycle.paths().root().join("publications");
        let publication = std::fs::read_dir(publications)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::write(publication, b"not a publication").unwrap();

        let CurrentRead::Unavailable(status) = access.current().unwrap() else {
            panic!("invalid publication must not be served");
        };
        assert!(matches!(
            status.availability,
            DerivedHistoryAvailability::Quarantined | DerivedHistoryAvailability::Unavailable
        ));
        wait_for_background_rebuild(&access, "invalid publication recovery");
        assert!(matches!(access.current().unwrap(), CurrentRead::Ready(_)));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_sidecar_does_not_block_background_startup() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp, access) = active_history(1);
        let lifecycle = access.lifecycle().expect("test access is active");
        let publications = lifecycle.paths().root().join("publications");
        std::fs::set_permissions(&publications, std::fs::Permissions::from_mode(0o000)).unwrap();

        let started = access.start_background_rebuild();

        std::fs::set_permissions(&publications, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            started.is_ok(),
            "sidecar status must be read in the worker: {started:?}"
        );
        wait_for_background_rebuild(&access, "unreadable sidecar status");
    }

    #[test]
    fn published_rebuild_replaces_the_cached_reader_and_projection_stamp() {
        let (_temp, access) = active_history(2);
        let DerivedHistoryRoute::Ready(before) = access.freshness().unwrap() else {
            panic!("initial generation should be current");
        };
        let lifecycle = access.lifecycle().expect("test access should be active");

        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();

        let DerivedHistoryRoute::Ready(after) = access.freshness().unwrap() else {
            panic!("replacement generation should be current");
        };
        assert_eq!(after.event_count, before.event_count);
        assert_ne!(after.projection_stamp, before.projection_stamp);
    }

    #[test]
    fn active_bodyless_history_matrix_matches_the_authoritative_projection() {
        let revision_id = RevisionId::new(format!("rev:sha256:{}", "44".repeat(32)));
        let object_id = ObjectId::new(format!("object:sha256:{}", "55".repeat(32)));
        let capture = captured_revision(&revision_id, &object_id, "2026-07-28T00:00:01Z");
        let selected = observation(&revision_id, "CoDe", "2026-07-28T00:00:02Z");
        let initialized = review_initialized(3);
        let selected_id = selected.event_id.clone();
        let capture_cursor = HistoryCursor {
            occurred_at: capture.occurred_at.clone(),
            event_id: capture.event_id.clone(),
        };
        let events = vec![initialized, selected, capture];
        let (_temp, access) = active_history_from_events(events.clone());
        let config = BaseProjectionConfig::default();
        let base = history_base_from_events(&events, &config, None).unwrap();
        let matrix = vec![
            (
                HistoryQuery::default(),
                HistoryPage {
                    limit: Some(2),
                    ..HistoryPage::default()
                },
            ),
            (
                HistoryQuery {
                    order: HistoryOrder::Desc,
                    ..HistoryQuery::default()
                },
                HistoryPage {
                    limit: Some(2),
                    offset: Some(1),
                    ..HistoryPage::default()
                },
            ),
            (
                HistoryQuery::default(),
                HistoryPage {
                    limit: Some(2),
                    at: Some(selected_id),
                    ..HistoryPage::default()
                },
            ),
            (
                HistoryQuery::default(),
                HistoryPage {
                    limit: Some(2),
                    after: Some(capture_cursor),
                    ..HistoryPage::default()
                },
            ),
            (
                HistoryQuery {
                    track: Some("code".to_owned()),
                    ..HistoryQuery::default()
                },
                HistoryPage::default(),
            ),
            (
                HistoryQuery {
                    snapshot: Some(object_id.as_str().to_owned()),
                    ..HistoryQuery::default()
                },
                HistoryPage::default(),
            ),
            (
                HistoryQuery {
                    revision: Some(revision_id),
                    ..HistoryQuery::default()
                },
                HistoryPage::default(),
            ),
            (
                HistoryQuery {
                    types: Some(BTreeSet::from(["review_observation_recorded".to_owned()])),
                    ..HistoryQuery::default()
                },
                HistoryPage::default(),
            ),
        ];

        for (query, page) in matrix {
            let expected = apply_history_query(&base, &query, &page);
            let DerivedHistoryRoute::Ready(actual) =
                access.history(&query, &page, &config).unwrap()
            else {
                panic!("active matrix row should be current");
            };
            assert_eq!(
                serde_json::to_value(&actual.entries).unwrap(),
                serde_json::to_value(&expected.entries).unwrap()
            );
            assert_eq!(actual.event_count, expected.event_count);
            assert_eq!(actual.facets, expected.facets);
            assert_eq!(actual.match_count, expected.match_count);
            assert_eq!(actual.offset, expected.offset);
            assert_eq!(actual.match_index, expected.match_index);
            assert_eq!(actual.diagnostics, expected.diagnostics);
            assert_eq!(actual.query_notices, expected.query_notices);
            assert_eq!(actual.distinct_values, expected.distinct_values);
        }
    }

    #[test]
    fn active_history_excludes_task_subject_input_requests() {
        let task_attempt_id = WorkObjectId::new("task-attempt:sha256:history");
        let journal_id = JournalId::new("journal:history:task");
        let input_request_id = InputRequestId::new("input-request:sha256:history");
        let response_id = InputRequestResponseId::new("input-request-response:sha256:history");
        let task_target = TaskTargetRef::TaskAttempt {
            task_attempt_id: task_attempt_id.clone(),
        };
        let mut request = task_input_request_event_with_target(
            &task_attempt_id,
            &journal_id,
            &input_request_id,
            "history-task-request",
            "2026-07-28T00:00:01Z",
            TargetRef::Task(task_target),
            "task-only request",
        );
        request.target.track_id = Some(TrackId::new("agent:test"));
        let mut response = user_response_event(
            &input_request_id,
            &response_id,
            InputRequestResponseOutcome::Approved,
            AssertionMode::Operative,
            "2026-07-28T00:00:02Z",
        );
        response.target.track_id = Some(TrackId::new("agent:test"));
        let review = review_initialized(3);
        let events = vec![review.clone(), request, response];
        let (_temp, access) = active_history_from_events(events.clone());
        let config = BaseProjectionConfig::default();
        let expected = apply_history_query(
            &history_base_from_events(&events, &config, None).unwrap(),
            &HistoryQuery::default(),
            &HistoryPage::default(),
        );

        let DerivedHistoryRoute::Ready(actual) = access
            .history(&HistoryQuery::default(), &HistoryPage::default(), &config)
            .unwrap()
        else {
            panic!("active history should be current");
        };
        assert_eq!(actual.match_count, 1);
        assert_eq!(actual.entries.len(), 1);
        assert_eq!(actual.entries[0].event_id, review.event_id);
        assert_eq!(
            serde_json::to_value(&actual.entries).unwrap(),
            serde_json::to_value(&expected.entries).unwrap()
        );
        assert_eq!(actual.facets, expected.facets);
        assert_eq!(actual.distinct_values, expected.distinct_values);
    }

    #[test]
    fn active_new_count_matches_the_authoritative_bodyless_matrix() {
        let revision_id = RevisionId::new(format!("rev:sha256:{}", "66".repeat(32)));
        let object_id = ObjectId::new(format!("object:sha256:{}", "77".repeat(32)));
        let capture = captured_revision(&revision_id, &object_id, "2026-07-28T00:00:01Z");
        let selected = observation(&revision_id, "CoDe", "2026-07-28T00:00:02Z");
        let since = HistoryCursor {
            occurred_at: capture.occurred_at.clone(),
            event_id: capture.event_id.clone(),
        };
        let events = vec![review_initialized(3), selected, capture];
        let (_temp, access) = active_history_from_events(events.clone());
        let config = BaseProjectionConfig::default();
        let base = history_base_from_events(&events, &config, None).unwrap();
        let matrix = [
            HistoryQuery::default(),
            HistoryQuery {
                track: Some("code".to_owned()),
                ..HistoryQuery::default()
            },
            HistoryQuery {
                snapshot: Some(object_id.as_str().to_owned()),
                ..HistoryQuery::default()
            },
            HistoryQuery {
                revision: Some(revision_id),
                ..HistoryQuery::default()
            },
            HistoryQuery {
                types: Some(BTreeSet::from(["review_observation_recorded".to_owned()])),
                ..HistoryQuery::default()
            },
        ];

        for query in matrix {
            let expected = count_new_since(&base, &query, &since);
            let DerivedHistoryRoute::Ready(actual) = access.new_count(&query, &since).unwrap()
            else {
                panic!("active new-count row should be current");
            };
            assert_eq!(actual.new_count, expected);
        }
    }

    #[test]
    fn active_history_clamps_offsets_and_tolerates_edge_cursor_inputs() {
        let (_temp, access) = active_history(7);
        let config = BaseProjectionConfig::default();

        for page in [
            HistoryPage {
                limit: Some(2),
                offset: Some(99),
                ..HistoryPage::default()
            },
            HistoryPage {
                limit: Some(usize::MAX),
                offset: Some(usize::MAX),
                ..HistoryPage::default()
            },
        ] {
            let DerivedHistoryRoute::Ready(actual) = access
                .history(&HistoryQuery::default(), &page, &config)
                .unwrap()
            else {
                panic!("active history should be current");
            };
            assert_eq!(actual.offset, 7);
            assert!(actual.entries.is_empty());
        }

        let malformed = HistoryCursor {
            occurred_at: "garbage".to_owned(),
            event_id: crate::model::EventId::new("evt:sha256:before-all-legal-instants"),
        };
        let DerivedHistoryRoute::Ready(actual) = access
            .new_count(&HistoryQuery::default(), &malformed)
            .unwrap()
        else {
            panic!("active new-count should be current");
        };
        assert_eq!(actual.new_count, 7);
    }

    #[test]
    fn freshness_rejects_a_semantic_checkpoint_behind_the_cursor_head() {
        let (temp, access) = active_history(2);
        let lifecycle = access.lifecycle().expect("test access should be active");
        let generation_id = lifecycle
            .published_generation_id()
            .unwrap()
            .expect("rebuild should publish a generation");
        let database = lifecycle
            .paths()
            .generation(&generation_id)
            .join("cursor.sqlite3");
        let connection = rusqlite::Connection::open(database).unwrap();
        connection
            .execute_batch(
                "UPDATE locator_checkpoint SET applied_sequence = 1 WHERE singleton = 1;
                 UPDATE semantic_meta SET applied_sequence = 1 WHERE singleton = 1;
                 UPDATE product_history_meta SET applied_sequence = 1 WHERE singleton = 1;",
            )
            .unwrap();
        drop(connection);

        let cold = DerivedHistoryAccess::from_mode(DerivedHistoryMode::Active {
            lifecycle: lifecycle.clone(),
            current: Mutex::new(None),
            store_identity: "store:test".to_owned(),
            backend: StoreBackend::Local(temp.path().to_path_buf()),
        });
        let DerivedHistoryRoute::Unavailable(status) = cold.freshness().unwrap() else {
            panic!("a lagging semantic checkpoint must not look current");
        };
        assert_eq!(status.availability, DerivedHistoryAvailability::CatchingUp);

        let rebuild_lease = lifecycle.paths().try_rebuild_lease().unwrap();
        let DerivedHistoryRoute::Unavailable(status) = cold.freshness().unwrap() else {
            panic!("a cached lagging checkpoint must not look current");
        };
        assert_eq!(status.availability, DerivedHistoryAvailability::CatchingUp);
        assert!(
            !cold.rebuild_in_flight(),
            "current-generation maintenance must not report an N+1 rebuild"
        );
        wait_for_background_rebuild(&cold, "lagging checkpoint maintenance");
        assert_eq!(
            lifecycle.published_generation_id().unwrap().as_deref(),
            Some(generation_id.as_str()),
            "lagging maintenance must not publish a replacement generation"
        );
        drop(rebuild_lease);
    }

    #[test]
    fn cached_generation_failure_is_typed_and_recovers_without_restart() {
        let (_temp, access) = active_history(1);
        assert!(matches!(
            access.freshness().unwrap(),
            DerivedHistoryRoute::Ready(_)
        ));
        let lifecycle = access.lifecycle().expect("test access is active");
        let generation_id = lifecycle
            .published_generation_id()
            .unwrap()
            .expect("generation is published");
        let database = lifecycle
            .paths()
            .generation(&generation_id)
            .join("cursor.sqlite3");
        rusqlite::Connection::open(database)
            .unwrap()
            .execute_batch("DROP TABLE cursor_meta;")
            .unwrap();

        let CurrentRead::Unavailable(status) = access.current().unwrap() else {
            panic!("a damaged cached generation must not be served");
        };
        assert_eq!(status.availability, DerivedHistoryAvailability::Unavailable);
        wait_for_current_generation(&access, "cached generation recovery");
    }

    #[cfg(unix)]
    #[test]
    fn background_worker_retries_a_transient_promotion_failure() {
        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let Some(generations) = deny_generation_promotion(&access) else {
            eprintln!("skipped: permissions are not enforced for root");
            return;
        };

        access.start_background_rebuild().unwrap();
        wait_for_worker_stage(
            &access,
            "waiting_after_transient_failure",
            "promotion failure retry",
        );
        allow_generation_promotion(&generations);

        // Observe only: a reader request would start a fresh worker.
        let started = std::time::Instant::now();
        let deadline = started + HANG_GUARD;
        loop {
            let status = access.lifecycle_status();
            if status.availability == DerivedHistoryAvailability::Current
                && !status.rebuild_in_flight
            {
                break;
            }
            access.runtime.assert_background_worker_before_deadline(
                &format!("promotion retry (last status {status:?})"),
                started,
                deadline,
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        wait_for_background_rebuild(&access, "promotion retry");
    }

    #[test]
    fn background_worker_retries_unproven_pre_publication_authority() {
        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let store_root = access
            .lifecycle()
            .expect("test access is active")
            .store_root()
            .to_path_buf();
        queue_authority_check(
            &store_root,
            AuthorityCheckSite::PrePublication,
            unproven_check("NTFS journal byte work cap was exhausted", 1_048_576, 1_234),
        );

        access.start_background_rebuild().unwrap();
        wait_for_background_publication(&access, "unproven pre-publication authority");

        assert_eq!(
            take_queued_authority_check(&store_root, AuthorityCheckSite::PrePublication),
            None,
            "the worker never reached the queued pre-publication check"
        );
    }

    #[test]
    fn background_worker_retries_unproven_bootstrap_authority() {
        assert_background_worker_retries_bootstrap_check(
            unproven_check("NTFS journal byte work cap was exhausted", 1_048_576, 1_234),
            "unproven bootstrap authority",
        );
    }

    #[test]
    fn background_worker_retries_a_proven_bootstrap_change() {
        assert_background_worker_retries_bootstrap_check(
            changed_check("continuous NTFS journal interval contains an event-carrier change"),
            "proven bootstrap change",
        );
    }

    #[test]
    fn only_a_native_journal_cursor_proves_the_journal_active() {
        use crate::session::store::backend::JournalChangeStamp;
        let observed = |native_cursor: serde_json::Value| -> JournalChangeStamp {
            serde_json::from_value(serde_json::json!({
                "state": "observed",
                "identity_sha256": "identity",
                "change_sha256": "change",
                "entry_count": null,
                "native_cursor": native_cursor,
            }))
            .unwrap()
        };
        let cursor = serde_json::json!({
            "journalId": 1,
            "nextUsn": 2,
            "directoryFileReference": 3,
            "volumeSerialNumber": 4,
        });
        let unavailable = crate::error::JournalUnavailable {
            volume: "D:".to_owned(),
            os_error: 1179,
        };
        let cases = [
            ("native cursor", Ok(observed(cursor)), JournalProbe::Active),
            (
                "journal unavailable",
                Err(crate::error::ShoreError::JournalUnavailable(
                    unavailable.clone(),
                )),
                JournalProbe::Unavailable(unavailable),
            ),
            // `events/` missing: the journal was never queried.
            (
                "absent stamp",
                Ok(JournalChangeStamp::Absent),
                JournalProbe::Inconclusive,
            ),
            (
                "stamp without a cursor",
                Ok(observed(serde_json::Value::Null)),
                JournalProbe::Inconclusive,
            ),
            (
                "access denied",
                Err(crate::error::ShoreError::Message(
                    "could not inspect journal events directory: access denied".to_owned(),
                )),
                JournalProbe::Inconclusive,
            ),
        ];
        for (case, stamp, expected) in cases {
            assert_eq!(JournalProbe::from_change_stamp(stamp), expected, "{case}");
        }
    }

    #[test]
    fn background_worker_gives_up_once_on_a_volume_without_a_journal() {
        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let store_root = access
            .lifecycle()
            .expect("test access is active")
            .store_root()
            .to_path_buf();
        queue_authority_journal_unavailable(
            &store_root,
            AuthorityCheckSite::BootstrapPopulation,
            crate::error::JournalUnavailable {
                volume: "D:".to_owned(),
                os_error: 1179,
            },
        );

        access.start_background_rebuild().unwrap();
        wait_for_background_rebuild(&access, "journal unavailable");

        assert_eq!(
            take_queued_authority_journal_unavailable(
                &store_root,
                AuthorityCheckSite::BootstrapPopulation
            ),
            None,
            "the worker never reached the bootstrap authority check"
        );
        assert_eq!(
            access.runtime.background_worker_retry_count(),
            0,
            "a volume without a journal must not spend the retry budget: {}",
            access.runtime.background_worker_stage()
        );
        let still_inactive = crate::error::JournalUnavailable {
            volume: "D:".to_owned(),
            os_error: 1179,
        };
        queue_status_probe(
            &store_root,
            JournalProbe::Unavailable(still_inactive.clone()),
        );
        let status = access.lifecycle_status();
        assert_eq!(
            status.availability,
            DerivedHistoryAvailability::Unavailable,
            "{status:?}"
        );
        assert_eq!(
            status.reason,
            Some(DerivedHistoryUnavailableReason::JournalUnavailable),
            "{status:?}"
        );
        let detail = status.detail.as_deref().unwrap_or_default();
        for expected in [
            "background recovery stopped: journal_unavailable",
            "volume D: (os error 1179)",
            "fsutil usn createjournal m=<size> a=<delta> D:",
            "POINTBREAK_DERIVED_ACCESS=off",
        ] {
            assert!(detail.contains(expected), "{expected:?} missing: {detail}");
        }
        let document = serde_json::to_value(&status).unwrap();
        assert_eq!(document["reason"], "journal_unavailable");
        assert_eq!(document["availability"], "unavailable");

        // A probe that fails or never queries the journal proves nothing, so
        // the stopped worker's reason stands, observation after observation.
        // Every outcome is queued: a real probe on an NTFS runner proves the
        // journal active.
        for observation in ["first inconclusive", "repeated inconclusive"] {
            queue_status_probe(&store_root, JournalProbe::Inconclusive);
            let status = access.lifecycle_status();
            assert_eq!(
                status.reason,
                Some(DerivedHistoryUnavailableReason::JournalUnavailable),
                "{observation}: {status:?}"
            );
            assert_eq!(
                status.availability,
                DerivedHistoryAvailability::Unavailable,
                "{observation}: {status:?}"
            );
            let detail = status.detail.as_deref().unwrap_or_default();
            assert!(
                detail.contains("background recovery stopped: journal_unavailable"),
                "{observation}: {detail}"
            );
        }

        // An administrator creates the journal: the probe now proves it
        // active, so the stopped worker's reason is retired rather than
        // repeated, and availability stays fail-closed until a generation is
        // proven. Later inconclusive probes do not bring the reason back.
        for (observation, probe) in [
            ("active", JournalProbe::Active),
            ("inconclusive afterward", JournalProbe::Inconclusive),
        ] {
            queue_status_probe(&store_root, probe);
            let status = access.lifecycle_status();
            assert_eq!(status.reason, None, "{observation}: {status:?}");
            assert!(
                matches!(
                    status.availability,
                    DerivedHistoryAvailability::Absent
                        | DerivedHistoryAvailability::RebuildRequired
                ),
                "{observation}: {status:?}"
            );
            let detail = status.detail.as_deref().unwrap_or_default();
            assert!(
                !detail.contains("journal_unavailable"),
                "{observation}: {detail}"
            );
            assert!(
                serde_json::to_value(&status)
                    .unwrap()
                    .get("reason")
                    .is_none(),
                "{observation}: {status:?}"
            );
        }

        // Deleted again later: only the live probe names it; the retired
        // worker record does not come back.
        queue_status_probe(&store_root, JournalProbe::Unavailable(still_inactive));
        let status = access.lifecycle_status();
        assert_eq!(
            status.reason,
            Some(DerivedHistoryUnavailableReason::JournalUnavailable),
            "{status:?}"
        );
        let detail = status.detail.as_deref().unwrap_or_default();
        assert!(
            !detail.contains("background recovery stopped"),
            "the retired record must stay retired: {detail}"
        );
    }

    /// Native evidence for a volume without an active NTFS change journal.
    /// Only the dispatch-only `journal-unavailable` job in
    /// `.github/workflows/windows-ci-measure.yml` runs it, after deleting the
    /// journal on the runner's disposable `D:`. It proves the backend reports
    /// the typed state, status names it before and after the worker runs, and
    /// the worker gives up without a single retry, then writes a receipt.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs an NTFS volume without a USN journal; see windows-ci-measure.yml"]
    fn native_volume_without_a_journal_reports_typed_unavailability_without_retries() {
        let root = std::env::var_os("POINTBREAK_JOURNAL_EVIDENCE_ROOT").expect(
            "POINTBREAK_JOURNAL_EVIDENCE_ROOT names a directory on the journal-less volume",
        );
        let receipt_path = std::env::var_os("POINTBREAK_JOURNAL_EVIDENCE_RECEIPT")
            .expect("POINTBREAK_JOURNAL_EVIDENCE_RECEIPT names the receipt file");
        std::fs::create_dir_all(&root).unwrap();
        let temp = tempfile::Builder::new()
            .prefix("pb-825-")
            .tempdir_in(&root)
            .unwrap();
        let (temp, access) = unbuilt_active_history_in(temp, vec![review_initialized(0)]);

        let backend = crate::session::derived_access::QualificationLocalJournal::new(temp.path())
            .change_stamp();
        let Err(crate::error::ShoreError::JournalUnavailable(unavailable)) = &backend else {
            panic!("the backend must report the typed state on this volume: {backend:?}");
        };
        assert_eq!(unavailable.os_error, 1179, "{unavailable:?}");
        // The volume is named the way `fsutil` takes it, e.g. `D:`.
        let drive = root.to_string_lossy().chars().take(2).collect::<String>();
        assert!(
            unavailable.volume.eq_ignore_ascii_case(&drive),
            "{unavailable:?} should name {drive}"
        );

        // A process that has not run the worker still names the reason.
        let before_worker = access.lifecycle_status();
        assert_eq!(
            before_worker.reason,
            Some(DerivedHistoryUnavailableReason::JournalUnavailable),
            "{before_worker:?}"
        );
        assert_eq!(
            before_worker.availability,
            DerivedHistoryAvailability::Unavailable
        );

        access.start_background_rebuild().unwrap();
        wait_for_background_rebuild(&access, "native journal unavailable");
        let worker_retry_count = access.runtime.background_worker_retry_count();
        let worker_final_stage = access.runtime.background_worker_stage();
        let after_worker = access.lifecycle_status();

        let receipt = serde_json::json!({
            "schema": "pointbreak.journal-unavailable-native-evidence",
            "issue": 825,
            "storeVolume": unavailable.volume,
            "osError": unavailable.os_error,
            "backendError": backend.as_ref().unwrap_err().to_string(),
            "statusBeforeWorker": before_worker,
            "workerRetryCount": worker_retry_count,
            "workerFinalStage": worker_final_stage,
            "statusAfterWorker": after_worker,
        });
        std::fs::write(&receipt_path, serde_json::to_vec_pretty(&receipt).unwrap()).unwrap();
        println!("{}", serde_json::to_string_pretty(&receipt).unwrap());

        assert_eq!(worker_retry_count, 0, "{receipt}");
        assert_eq!(
            after_worker.reason,
            Some(DerivedHistoryUnavailableReason::JournalUnavailable),
            "{receipt}"
        );
        assert!(
            after_worker.detail.as_deref().is_some_and(
                |detail| detail.contains("background recovery stopped: journal_unavailable")
            ),
            "{receipt}"
        );
    }

    fn assert_background_worker_retries_bootstrap_check(check: JournalChangeCheck, context: &str) {
        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let store_root = access
            .lifecycle()
            .expect("test access is active")
            .store_root()
            .to_path_buf();
        queue_authority_check(&store_root, AuthorityCheckSite::BootstrapPopulation, check);

        access.start_background_rebuild().unwrap();
        wait_for_background_publication(&access, context);

        assert_eq!(
            take_queued_authority_check(&store_root, AuthorityCheckSite::BootstrapPopulation),
            None,
            "{context}: the worker never reached the queued bootstrap check"
        );
    }

    /// Wait for the background worker to return, then require that it
    /// published a current generation.
    fn wait_for_background_publication(access: &DerivedHistoryAccess, context: &str) {
        wait_for_background_rebuild(access, context);
        let status = access.lifecycle_status();
        assert_eq!(
            status.availability,
            DerivedHistoryAvailability::Current,
            "{context}: the worker returned without publishing: {status:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn abandoned_background_recovery_is_reported_in_lifecycle_status() {
        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let Some(generations) = deny_generation_promotion(&access) else {
            eprintln!("skipped: permissions are not enforced for root");
            return;
        };

        access.start_background_rebuild().unwrap();
        wait_for_background_rebuild(&access, "abandoned promotion retry");
        let status = access.lifecycle_status();
        allow_generation_promotion(&generations);

        assert!(!status.rebuild_in_flight, "{status:?}");
        assert!(
            status
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("background recovery stopped: ")),
            "{status:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_restarted_then_cancelled_recovery_does_not_report_a_stale_failure() {
        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let Some(generations) = deny_generation_promotion(&access) else {
            eprintln!("skipped: permissions are not enforced for root");
            return;
        };
        access.start_background_rebuild().unwrap();
        wait_for_background_rebuild(&access, "abandoned promotion retry");
        assert!(
            access
                .lifecycle_status()
                .detail
                .is_some_and(|detail| detail.contains("background recovery stopped")),
            "the first run must give up: {:?}",
            access.lifecycle_status()
        );

        access.restart_background_rebuild().unwrap();
        access.cancel_background_rebuild().unwrap();
        let status = access.lifecycle_status();
        allow_generation_promotion(&generations);

        assert!(
            !status
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("background recovery stopped")),
            "a cancelled restart reported the earlier run's failure: {status:?}"
        );
    }

    #[test]
    fn a_transient_read_failure_is_classified_again_before_rebuilding() {
        let (_temp, access) = active_history(1);
        let lifecycle = access.lifecycle().expect("test access is active");
        let generation_id = lifecycle
            .published_generation_id()
            .unwrap()
            .expect("generation is published");
        // A directory where the WAL belongs is a derived read failure, not
        // invalid state.
        let wal = lifecycle
            .paths()
            .generation(&generation_id)
            .join("cursor.sqlite3-wal");
        std::fs::create_dir(&wal).unwrap();

        access.start_background_rebuild().unwrap();
        wait_for_worker_stage(
            &access,
            "waiting_after_transient_failure",
            "transient read failure",
        );
        std::fs::remove_dir(&wal).unwrap();
        wait_for_background_rebuild(&access, "transient read failure");

        let status = access.lifecycle_status();
        assert_eq!(
            status.availability,
            DerivedHistoryAvailability::Current,
            "{status:?}"
        );
        assert_eq!(
            lifecycle.published_generation_id().unwrap().as_deref(),
            Some(generation_id.as_str()),
            "a read failure that cleared must not trigger a rebuild"
        );
    }

    #[test]
    fn a_persistent_read_failure_still_rebuilds_after_the_retry_budget() {
        let (_temp, access) = active_history(1);
        let lifecycle = access.lifecycle().expect("test access is active");
        let generation_id = lifecycle
            .published_generation_id()
            .unwrap()
            .expect("generation is published");
        std::fs::create_dir(
            lifecycle
                .paths()
                .generation(&generation_id)
                .join("cursor.sqlite3-wal"),
        )
        .unwrap();

        access.start_background_rebuild().unwrap();
        wait_for_background_rebuild(&access, "persistent read failure");

        let status = access.lifecycle_status();
        assert_eq!(
            status.availability,
            DerivedHistoryAvailability::Current,
            "{status:?}"
        );
        assert_ne!(
            lifecycle.published_generation_id().unwrap().as_deref(),
            Some(generation_id.as_str()),
            "the unreadable generation is replaced once the budget is spent"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_synchronous_repair_retires_an_earlier_background_failure() {
        let (temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        let Some(generations) = deny_generation_promotion(&access) else {
            eprintln!("skipped: permissions are not enforced for root");
            return;
        };
        access.start_background_rebuild().unwrap();
        wait_for_background_rebuild(&access, "abandoned promotion retry");
        allow_generation_promotion(&generations);
        assert!(
            access
                .lifecycle_status()
                .detail
                .is_some_and(|detail| detail.contains("background recovery stopped")),
            "the background run must give up first: {:?}",
            access.lifecycle_status()
        );

        access
            .rebuild(|_| DerivedHistoryControl::Continue)
            .expect("synchronous repair");
        EventStore::open(temp.path())
            .record_event_once(&review_initialized(1))
            .unwrap();
        let status = access.lifecycle_status();

        assert_ne!(
            status.availability,
            DerivedHistoryAvailability::Current,
            "the append must leave derived history behind: {status:?}"
        );
        assert!(!status.rebuild_in_flight, "{status:?}");
        assert!(
            !status
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("background recovery stopped")),
            "a failure from before the repair was reported: {status:?}"
        );
    }

    /// Force a background give-up recorded while no generation is published.
    #[cfg(unix)]
    fn give_up_before_any_publication(access: &DerivedHistoryAccess) -> bool {
        let Some(generations) = deny_generation_promotion(access) else {
            eprintln!("skipped: permissions are not enforced for root");
            return false;
        };
        access.start_background_rebuild().unwrap();
        wait_for_background_rebuild(access, "abandoned promotion retry");
        allow_generation_promotion(&generations);
        assert!(
            access
                .lifecycle_status()
                .detail
                .is_some_and(|detail| detail.contains("background recovery stopped")),
            "the background run must give up first: {:?}",
            access.lifecycle_status()
        );
        true
    }

    #[cfg(unix)]
    fn assert_no_background_failure(access: &DerivedHistoryAccess, context: &str) {
        let status = access.lifecycle_status();
        assert!(
            !status
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("background recovery stopped")),
            "{context}: {status:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_synchronous_repair_retires_the_failure_before_any_later_removal() {
        let (temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        if !give_up_before_any_publication(&access) {
            return;
        }

        access
            .rebuild(|_| DerivedHistoryControl::Continue)
            .expect("synchronous repair");
        // Remove the repaired publication before anything observes it.
        DerivedAccessLifecycle::new(
            DerivedAccessProfile::SqliteWalBodylessV1,
            temp.path(),
            "store:test",
        )
        .unwrap()
        .retire()
        .unwrap()
        .expect("a root to retire");

        assert_no_background_failure(&access, "a failure from before the repair was reported");
    }

    #[cfg(unix)]
    #[test]
    fn an_observed_repair_elsewhere_retires_the_failure_before_a_later_removal() {
        let (temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        if !give_up_before_any_publication(&access) {
            return;
        }
        // A repair and a later removal by another lifecycle, as another
        // process would make them.
        let elsewhere = DerivedAccessLifecycle::new(
            DerivedAccessProfile::SqliteWalBodylessV1,
            temp.path(),
            "store:test",
        )
        .unwrap();
        elsewhere.rebuild(|_| LifecycleControl::Continue).unwrap();
        assert_eq!(
            access.lifecycle_status().availability,
            DerivedHistoryAvailability::Current
        );
        elsewhere.retire().unwrap().expect("a root to retire");

        assert_no_background_failure(
            &access,
            "a failure from before an observed repair was reported",
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_publication_neither_reports_nor_retires_a_background_failure() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        if !give_up_before_any_publication(&access) {
            return;
        }
        let publications = access
            .lifecycle()
            .expect("test access is active")
            .paths()
            .root()
            .join("publications");

        std::fs::set_permissions(&publications, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = access.lifecycle_status();
        std::fs::set_permissions(&publications, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert!(
            !unreadable
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("background recovery stopped")),
            "an unreadable publication is not the state the run failed on: {unreadable:?}"
        );
        assert!(
            access
                .lifecycle_status()
                .detail
                .is_some_and(|detail| detail.contains("background recovery stopped")),
            "an unreadable observation must not retire the failure: {:?}",
            access.lifecycle_status()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failure_recorded_on_an_unreadable_publication_is_never_attributed() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp, access) = unbuilt_active_history_from_events(vec![review_initialized(0)]);
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: permissions are not enforced for root");
            return;
        }
        let paths = access.lifecycle().expect("test access is active").paths();
        paths.ensure_scaffold().unwrap();
        let publications = paths.root().join("publications");
        std::fs::set_permissions(&publications, std::fs::Permissions::from_mode(0o000)).unwrap();

        // The worker gives up while it cannot read which generation is
        // published, so its reason has no publication state to belong to.
        access.start_background_rebuild().unwrap();
        wait_for_background_rebuild(&access, "unreadable publication give-up");
        let unreadable = access.lifecycle_status();
        std::fs::set_permissions(&publications, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert!(
            !unreadable
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("background recovery stopped")),
            "an unknown publication state was attributed to the stopped run: {unreadable:?}"
        );
        assert_no_background_failure(&access, "the reason was attributed once readable");
    }

    #[cfg(windows)]
    #[test]
    fn quarantine_survives_a_transient_external_handle() {
        use std::os::windows::fs::OpenOptionsExt;

        let (temp, access) = active_history(1);
        let lifecycle = access.lifecycle().expect("test access is active");
        let generation_id = lifecycle
            .published_generation_id()
            .unwrap()
            .expect("generation is published");
        let database = lifecycle
            .paths()
            .generation(&generation_id)
            .join("cursor.sqlite3");
        std::fs::write(&database, b"not sqlite").unwrap();
        // An external reader, such as an antivirus scan, that does not share
        // delete access blocks renaming the directory above the file.
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2) // FILE_SHARE_READ | FILE_SHARE_WRITE
            .open(&database)
            .unwrap();

        access.restart_background_rebuild().unwrap();
        let release = spawn_bounded(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(holder);
        });
        wait_for_background_rebuild(&access, "quarantine behind a transient external handle");
        release.wait("the external handle release");

        let quarantined = std::fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".quarantine-"))
            .count();
        assert_eq!(
            quarantined,
            1,
            "the invalid root was not moved aside: {:?}",
            access.lifecycle_status()
        );
        assert!(
            matches!(access.current().unwrap(), CurrentRead::Ready(_)),
            "no replacement was published: {:?}",
            access.lifecycle_status()
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_root_held_past_the_rename_retries_is_quarantined_by_a_later_classification() {
        use std::os::windows::fs::OpenOptionsExt;

        let (temp, access) = active_history(1);
        let lifecycle = access.lifecycle().expect("test access is active");
        let generation_id = lifecycle
            .published_generation_id()
            .unwrap()
            .expect("generation is published");
        let database = lifecycle
            .paths()
            .generation(&generation_id)
            .join("cursor.sqlite3");
        std::fs::write(&database, b"not sqlite").unwrap();
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2) // FILE_SHARE_READ | FILE_SHARE_WRITE
            .open(&database)
            .unwrap();

        access.restart_background_rebuild().unwrap();
        // The rename retries are spent while the holder stays open, so the
        // classifier defers; release it only once the worker is waiting.
        wait_for_worker_stage(
            &access,
            "waiting_after_transient_failure",
            "deferred quarantine",
        );
        assert!(
            lifecycle.paths().root().exists(),
            "the root cannot move while it is held"
        );
        drop(holder);
        wait_for_background_rebuild(&access, "deferred quarantine");

        let quarantined = std::fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".quarantine-"))
            .count();
        let status = access.lifecycle_status();
        assert_eq!(
            quarantined, 1,
            "the invalid root was not moved aside: {status:?}"
        );
        assert!(
            !status
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("background recovery stopped")),
            "{status:?}"
        );
        assert!(
            matches!(access.current().unwrap(), CurrentRead::Ready(_)),
            "no replacement was published: {status:?}"
        );
    }

    #[test]
    fn active_cursor_comparisons_normalize_legacy_unix_millis() {
        let revision_id = RevisionId::new(format!("rev:sha256:{}", "88".repeat(32)));
        let object_id = ObjectId::new(format!("object:sha256:{}", "99".repeat(32)));
        let older = captured_revision(&revision_id, &object_id, "unix-ms:0");
        let newer = observation(&revision_id, "code", "1970-01-01T00:00:01Z");
        let cursor = HistoryCursor {
            occurred_at: older.occurred_at.clone(),
            event_id: older.event_id.clone(),
        };
        let events = vec![review_initialized(3), newer.clone(), older];
        let (_temp, access) = active_history_from_events(events);

        let DerivedHistoryRoute::Ready(page) = access
            .history(
                &HistoryQuery::default(),
                &HistoryPage {
                    limit: Some(1),
                    after: Some(cursor.clone()),
                    ..HistoryPage::default()
                },
                &BaseProjectionConfig::default(),
            )
            .unwrap()
        else {
            panic!("active history should be current");
        };
        assert_eq!(page.offset, 1);
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].event_id, newer.event_id);

        let DerivedHistoryRoute::Ready(new_count) =
            access.new_count(&HistoryQuery::default(), &cursor).unwrap()
        else {
            panic!("active new-count should be current");
        };
        assert_eq!(new_count.new_count, 2);
    }

    /// A store whose stable and legacy derived roots both exist when the access
    /// object is constructed. The roots are created before `resolve` because the
    /// runtime decides its mode once, at construction.
    fn conflicting_namespace_access() -> (TempDir, DerivedHistoryAccess) {
        let repo = TempDir::new().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success()
        );
        let store_root = crate::session::store::resolution::resolve_read_store(repo.path())
            .unwrap()
            .store_dir()
            .to_path_buf();
        for namespace in [
            DerivedStorageNamespace::Stable,
            DerivedStorageNamespace::Legacy,
        ] {
            std::fs::create_dir_all(
                DerivedStorageLayout::for_namespace(&store_root, namespace).root(),
            )
            .unwrap();
        }
        let access = DerivedHistoryAccess::resolve(repo.path()).unwrap();
        assert_eq!(
            access.lifecycle_status().namespace,
            DerivedHistoryNamespace::Conflict,
            "fixture must be observed as a conflict"
        );
        (repo, access)
    }

    #[test]
    fn conflicting_namespace_is_observed_without_any_worker() {
        let (repo, access) = conflicting_namespace_access();
        let status = access.lifecycle_status();
        assert!(status.active);
        assert_eq!(status.availability, DerivedHistoryAvailability::Unavailable);
        assert_eq!(status.detail.as_deref(), Some(NAMESPACE_CONFLICT_DETAIL));
        access.start_background_rebuild().unwrap();
        access.restart_background_rebuild().unwrap();
        assert!(
            !access.rebuild_in_flight(),
            "a conflict has no lifecycle to run"
        );
        let store_root = crate::session::store::resolution::resolve_read_store(repo.path())
            .unwrap()
            .store_dir()
            .to_path_buf();
        for namespace in [
            DerivedStorageNamespace::Stable,
            DerivedStorageNamespace::Legacy,
        ] {
            assert!(
                DerivedStorageLayout::for_namespace(&store_root, namespace)
                    .root()
                    .exists(),
                "observation never moves a root aside"
            );
        }
    }

    #[test]
    fn conflicting_namespace_legacy_reads_are_typed_unavailable() {
        let (_repo, access) = conflicting_namespace_access();
        let config = BaseProjectionConfig::default();
        match access
            .history(&HistoryQuery::default(), &HistoryPage::default(), &config)
            .unwrap()
        {
            DerivedHistoryRoute::Unavailable(status) => {
                assert_eq!(status.availability, DerivedHistoryAvailability::Unavailable);
                assert_eq!(status.detail.as_deref(), Some(NAMESPACE_CONFLICT_DETAIL));
            }
            DerivedHistoryRoute::Off => panic!("a conflict is unavailable, not an off profile"),
            DerivedHistoryRoute::Ready(_) | DerivedHistoryRoute::ExhaustiveSearchFallback => {
                panic!("a conflict has no generation to serve")
            }
        }
    }
}
