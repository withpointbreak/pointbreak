//! Session product APIs keep derived storage and runtime types private.
//!
//! ```compile_fail
//! use pointbreak::session::{DerivedAccessRuntime, SqliteLocator};
//! ```

mod acknowledgement;
mod change_order;
pub use acknowledgement::{
    AuthorityWriteOutcomeV1, DerivedVisibilityTokenV1, DerivedWriteAcknowledgementV1,
    DerivedWriteAvailabilityV1, LegacyProjectionStateV1, OperationReceiptAcknowledgementV1,
    OperationReceiptStateV1, WriteAcknowledgementV1,
};
pub mod adapter;
#[cfg(any(target_os = "macos", windows))]
pub(crate) mod append_progress;
#[cfg(any(target_os = "macos", windows))]
#[doc(hidden)]
pub use append_progress::{
    AppendExit, AuditExit, AuditLimits, OwnedAppendBootstrap, OwnedAppendOperation,
    OwnedAuditBootstrap, OwnedDataCommand, OwnedProcessBootstrap, OwnedProcessExit,
    OwnedProcessFailure, enter_owned_data_command, run_disposable_append, run_disposable_audit,
    run_disposable_owner,
};
#[cfg(any(target_os = "macos", windows))]
#[doc(hidden)]
pub use append_progress::{OwnedDataOperation, OwnedDataRequest, run_owned_data_request};
#[cfg(feature = "bench")]
pub(crate) mod benchmark;
pub(crate) mod derived_access;
pub mod event;
pub mod evidence;
mod identity;
mod projection;
mod sensitivity_vocabulary;
mod signing;
mod store;
pub mod transfer;
mod workflow;

#[doc(hidden)]
pub use change_order::{
    AttentionWaitKeyV1, ChangeListOrderV1, ChangeOrderKey, ChangePageKeyV1, compare_change_order,
    is_strictly_ordered,
};
pub use derived_access::attention::{DerivedAttention, DerivedAttentionRoute};
#[doc(hidden)]
pub use derived_access::changes::{
    DerivedAttentionPageV1, DerivedAttentionPresentationV1, DerivedAttentionReasonPresentationV1,
    DerivedAttentionReasonV1, DerivedAuthorityFailureCodeV1, DerivedAuthorityFailureDocumentV1,
    DerivedChangeAccess, DerivedChangeAttentionFilterV1, DerivedChangeAvailabilityFilterV1,
    DerivedChangeGenerationV1, DerivedChangeOutcomeV1, DerivedChangePageBoundaryV1,
    DerivedChangePageContinuationV1, DerivedChangePageRequestV1, DerivedChangePageSelectionV1,
    DerivedChangePageV1, DerivedChangePageWindowV1, DerivedChangeSeekV1,
    DerivedExactRevisionReadV1, DerivedExactRevisionSessionV1, DerivedProjectionFailureCodeV1,
    DerivedProjectionUnavailableDocumentV1, DerivedReadSourceV1, ExactRevisionReadPlanV1,
    StrictChangeStampBinder, StrictChangeStampBindingV1,
};
#[doc(hidden)]
pub use derived_access::history::{
    DerivedHistoryAccess, DerivedHistoryAvailability, DerivedHistoryConflictPaths,
    DerivedHistoryControl, DerivedHistoryFreshness, DerivedHistoryLifecycleReceipt,
    DerivedHistoryLifecycleStatus, DerivedHistoryNamespace, DerivedHistoryNewCount,
    DerivedHistoryPage, DerivedHistoryProgress, DerivedHistoryProgressPhase, DerivedHistoryRoute,
    DerivedHistoryStatus, DerivedHistoryTransition, DerivedHistoryUnavailableReason,
};
#[doc(hidden)]
pub use derived_access::revisions::{
    ACTIVE_REVISION_PAGE_PROFILE, AUTHORITATIVE_REVISION_PAGE_PROFILE, DerivedRevisionDetail,
    DerivedRevisionDetailRoute, DerivedRevisionPage, DerivedRevisionPageRoute,
    REVISION_PAGE_DEFAULT_LIMIT, REVISION_PAGE_MAXIMUM_LIMIT, REVISION_PAGE_SCHEMA,
    RevisionPageCursor, RevisionPageRequest, RevisionPageRequestError, RevisionPageWork,
};
#[doc(hidden)]
pub use derived_access::threads::{DerivedThreads, DerivedThreadsRoute};
#[doc(hidden)]
pub use derived_access::timeline::{
    DerivedTimelineAdjacentWindowV1, DerivedTimelineExactRevisionV1, DerivedTimelineOrderV1,
    DerivedTimelinePageBoundaryV1, DerivedTimelinePageKeyV1, DerivedTimelinePagePositionV1,
    DerivedTimelinePageRequestError, DerivedTimelinePageRequestV1, DerivedTimelinePageV1,
    DerivedTimelineTraversalV1,
};
pub(crate) use projection::event_history::project_selected_event_history_without_trust;
pub(crate) use workflow::attention::{
    attention_events_for_revisions, attention_from_events_with_changes, attention_tier_rank,
};

/// Drain process-local, user-actionable diagnostics produced while coordinating
/// disposable derived state around authoritative writes.
#[doc(hidden)]
pub fn take_derived_write_diagnostics() -> Vec<ProjectionDiagnostic> {
    derived_access::writer::take_process_diagnostics()
        .into_iter()
        .map(|diagnostic| ProjectionDiagnostic {
            code: diagnostic.code.to_owned(),
            message: diagnostic.message,
        })
        .collect()
}
#[cfg(any(target_os = "macos", windows))]
#[doc(hidden)]
pub use append_progress::consumer::{
    OwnedChangeCommand, enter_owned_change_command, take_owned_change_diagnostic,
};
#[cfg(any(target_os = "macos", windows))]
#[doc(hidden)]
pub use append_progress::with_owned_inspector_request;
#[cfg(any(target_os = "macos", windows))]
#[doc(hidden)]
pub use derived_access::enrolled_inspector::{
    OwnedInspectorGeneration, OwnedInspectorPage, OwnedInspectorReader,
};
pub use event::{
    BodyContentType, IngestProvenance, IngestVia, event_signature_pre_authentication_encoding,
    event_to_be_signed,
};
pub use identity::{
    ActorAttributes, ActorAttributesMap, ActorAttributesStageOutcome, ActorAttributesWriteRecord,
    DelegationMap, DelegationRecord, DelegationStageOutcome, DelegationWriteRecord,
    PrincipalResolution, PrincipalSource, PrincipalStatus, PrincipalView, UnresolvedReason,
    actor_attributes_from_value, compare_event_instants, delegation_map_from_value,
    format_rfc3339_utc_millis, is_agent_actor_id, is_valid_actor_id, now_rfc3339_utc,
    parse_event_instant, principal_display_label, principal_resolution_for_writer,
    principal_view_for, resolve_writer_actor_id, stage_actor_attributes, stage_delegation,
};
pub(crate) use identity::{IngestClock, SystemIngestClock, current_timestamp, writer_from_options};
// The qualification seek regressions fold seek rows through the production
// fact folds; `projection` is otherwise private to this module.
#[cfg(all(test, feature = "bench"))]
pub(crate) use projection::change::{
    ChangeDocumentProjectionFact, ChangeProjectionFact, project_change_documents_from_facts,
    project_changes_from_facts,
};
pub use projection::cosignature::{
    EndorsementClassification, EndorsementReadback, EndorserAttributesView,
};
#[cfg(test)]
pub(crate) use projection::event_history::project_event_history;
pub(crate) use projection::state;
pub use projection::{
    ArtifactRemovalProjection, BodyContentState, ChangeClaimSupportV1, ChangeDocumentProjectionV1,
    ChangeLifecycleV1, ChangeLinkView, ChangeMembershipClaimViewV1, ChangeProjection,
    ChangeRelationClaimViewV1, ChangeTopologyV1, ChangeView, CommitEdgeSource,
    CommitOidGroupingProjection, ContentAvailabilityV1, CurrentCommitAssociation,
    CurrentRefAssociation, EngagementGrouping, EngagementLifecycle, EngagementView, LivenessScope,
    LivenessToken, ProjectionDiagnostic, RemovalClaim, RemovalOperativeStatus,
    RevisionClassificationFacet, RevisionCommitRangeProjection, RevisionCommitRangeView,
    RevisionRefUnavailableReasonV1, RevisionsByBase, SessionState, StoreIdIndex, SupersessionView,
    WithdrawnCommitAssociation, WithdrawnRefAssociation, change_document_projection_stamp,
    project_change_documents, project_changes, read_events, read_events_for_display,
    rebind_event_history_source_projection_stamp, revision_replacement_classification,
    revision_supersession_classification, store_id_index,
};
pub use sensitivity_vocabulary::{SensitivityKind, SensitivityPolicyOutcome, SensitivitySeverity};
pub use signing::{
    ArtifactAvailability, BestEffortSkipSink, COSIGNATURE_BINDING_MISMATCH_CODE,
    COSIGNATURE_INVALID_CODE, COSIGNATURE_TARGET_PENDING_CODE, COSIGNATURE_UNTRUSTED_SIGNER_CODE,
    CosignatureGateDecision, CosignatureVerification, EnrollmentDiff, EventSigningOptions,
    EventVerificationPolicy, EventVerificationView, IngestEventVerification, PrincipalPolicy,
    RemovalPolicy, TrustSet, allowed_signers_path_for_repo, enroll_signer,
    event_signature_trust_set, gate_cosignature_for_store, principal_sufficient, stage_enrollment,
    trust_set_to_value, verification_view, verify_cosignature, verify_event_signature,
};
pub(crate) use signing::{sign_event_if_requested, verify_events_for_ingest};
#[cfg(feature = "bench")]
pub(crate) use store::backend::{
    Journal, JournalChangeCheck, JournalChangeStamp, JournalChangeVerdict, LocalJournal,
};
#[cfg(test)]
pub(crate) use store::capabilities::AUTHORITY_CURSOR_SCHEMA_V2;
#[cfg(test)]
pub(crate) use store::compute_revision_fingerprint;
#[cfg(feature = "longitudinal-counting")]
pub(crate) use store::resolution::opaque_path_identity;
pub use store::{
    AuthorityCursorV2, EventWriteOutcome, ObjectArtifact, PublicReadCommandContextV1,
    StoreCapabilityInspection, StoreCapabilityStatus, StoreMode, StoreModeOutcome, StoreModeSource,
    StorePaths, activated_store_capability_for_repo, bounded_store_capability_status_for_repo,
    capture_worktree_fingerprint, change_reader_head_marker_for_repo, ensure_pointbreak_gitignore,
    event_log_head_marker, family_link_advisory, prepare_public_read_command_context_v1,
    read_bound_object_artifact, read_object_artifact, resolve_store_mode_for_repo,
    set_store_mode_for_repo, store_capability_for_repo, store_dir_for_repo, store_paths_for_repo,
};
pub(crate) use store::{
    EventStore, RepositoryPaths, RevisionFingerprint, SkippedEvent, build_object_artifact_v2,
    worktree_fingerprint_for_files,
};
pub(in crate::session) use store::{body_artifact, fingerprint, object_artifact, store_init};
#[cfg(any(target_os = "macos", windows))]
#[doc(hidden)]
pub use workflow::capture_owned_change_revision;
pub use workflow::review_summary::{
    ActorRelation, BackfillExclusion, COUNTED_INPUT_DIGEST_ALGORITHM, Count, CountedInputEntry,
    CountedInputKindCounts, CountedInputReceipt, CurrentAndHistorical, FirstCaptureResults,
    Measure, ObservedWindow, Population, ReceiptCheckOptions, ReceiptCheckResult,
    ReceiptEntryDifference, ReceiptEntryOutcome, ReviewSummary, ReviewSummaryOptions,
    ReviewSummaryResult, RoundCount, RoundProfile, RoutedReviewSummary, VerificationTally,
    check_counted_input_receipt, review_summary, review_summary_routed,
};
#[cfg(test)]
pub(crate) use workflow::review_summary::{
    AssessmentInput, CaptureInput, CommitAssociationInput, CountedEventRef, MembershipClaimInput,
    ReviewSummaryInputs, compute_review_summary,
};
pub use workflow::{
    ArtifactKind, ArtifactRef, AssessmentAddOptions, AssessmentAddResult, AssessmentRecordStatus,
    AssessmentShowFilters, AssessmentShowOptions, AssessmentShowResult, AssessmentTargetSelector,
    AssessmentView, AssociateCommitOptions, AssociateCommitResult, AssociateRefOptions,
    AssociateRefResult, AssociationAxis, AttentionAssessmentRecord, AttentionDetail,
    AttentionFreshness, AttentionFreshnessState, AttentionItem, AttentionListOptions,
    AttentionListResult, AttentionProjection, AttentionTier, BULK_ADOPTION_BACKUP_MANIFEST_FILE_V1,
    BULK_ADOPTION_BACKUP_RECEIPT_FILE_V1, BULK_ADOPTION_BACKUP_RESTORE_RECEIPT_SCHEMA_V1,
    BULK_ADOPTION_DRY_RUN_SCHEMA_V1, BULK_ADOPTION_EXECUTION_PLAN_FILE_V1,
    BULK_ADOPTION_MIGRATION_RECEIPT_SCHEMA_V1, BULK_ADOPTION_MINIMUM_READER_PROFILE_V1,
    BULK_ADOPTION_OWNER_DECISIONS_SCHEMA_V1, BaseEntry, BaseHistoryProjection,
    BaseProjectionConfig, BulkAdoptionBackupRestoreDispositionV1,
    BulkAdoptionBackupRestoreReceiptV1, BulkAdoptionDryRunAnomalyV1, BulkAdoptionDryRunChangeV1,
    BulkAdoptionDryRunDocumentV1, BulkAdoptionDryRunOptions, BulkAdoptionDryRunRootV1,
    BulkAdoptionMigrationDispositionV1, BulkAdoptionMigrationOptions,
    BulkAdoptionMigrationReceiptV1, BulkAdoptionOverlapIdentityDecisionV1,
    BulkAdoptionOwnerDecisionManifestV1, BulkAdoptionRetainedAllocationV1,
    BulkAdoptionRetainedManifestV1, CHANGE_OPERATION_SCHEMA_V1,
    CHANGE_REPLACEMENT_NOT_FOLLOWED_CODE, CHANGE_TIMELINE_QUERY_FIELDS, CaptureDiffstat,
    CaptureOptions, CaptureResult, ChangeAdvanceV1, ChangeCaptureOptions, ChangeCaptureReceiptV1,
    ChangeCaptureRevisionV1, ChangeCreateOptions, ChangeLinkOptions, ChangeMembershipOptions,
    ChangeMembershipWithdrawalOptions, ChangeOperationEventOutcomeV1,
    ChangeOperationEventReceiptV1, ChangeOperationReceiptV1, ChangeReaderPresentationV1,
    ChangeReaderReadyV1, ChangeReaderStateV1, ChangeRelationOptions,
    ChangeRelationWithdrawalOptions, CommitGraphCondition, CommitLiveness, CommitProofStateV1,
    CommitRangeSpec, CommitSourceStateV1, CompactOptions, CompactResult, CurrentAssessmentStatus,
    CurrentAssessmentView, DistinctValues, EVENT_QUERY_FIELDS, EventRecordExtras,
    EventSignatureRecordOptions, EventSignatureRecordResult, FactPortOptions, FactPortResultV1,
    HistoryCursor, HistoryOrder, HistoryPage, HistoryQuery, ImportArtifactOptions,
    ImportArtifactOutcome, ImportArtifactResult, ImportEventOptions, IngestEventsOptions,
    IngestEventsResult, InputRequestFetchOptions, InputRequestFetchResult, InputRequestListOptions,
    InputRequestListResult, InputRequestOpenOptions, InputRequestOpenResult,
    InputRequestRespondOptions, InputRequestRespondResult, InputRequestResponseView,
    InputRequestStatus, InputRequestStatusFilter, InputRequestTargetSelector, InputRequestView,
    KNOWN_QUERY_KEYS, LandCommitOptions, LandCommitPreviewV1, LandCommitResultV1,
    ListAssociationsOptions, ListAssociationsResult, LivenessEnrichment, MemberReadback,
    MigrateToCommonDirOptions, MigrateToCommonDirResult, ObservationAddOptions,
    ObservationAddResult, ObservationListOptions, ObservationListResult, ObservationStatus,
    ObservationTargetSelector, ObservationView, ParsedQuery, PublicReadAttentionFallbackV1,
    PublicReadAttentionRouteV1, PublicReadRevisionShowRouteV1, QueriedHistory, QueryClause,
    QueryDiagnostic, QueryDiagnosticCode, QuerySurface, RANGE_ANCHOR_FIELD, REF_REWRITTEN_CODE,
    REVIEW_CURSOR_SCHEMA_V1, REVISION_ATTENTION_VALUES, REVISION_QUERY_FIELDS, RefContinuity,
    RefContinuityReport, RefContinuityView, RefFilterMode, RemoveOptions, RemoveResult,
    RemoveSelector, RemovedContent, Retention, ReviewCursorRefusalV1, ReviewCursorSelectionV1,
    ReviewCursorV1, ReviewHistoryEntry, ReviewHistoryFilters, ReviewHistoryOptions,
    ReviewHistoryResult, ReviewHistorySummary, ReviewSourceBindingV1, ReviewSourceFingerprintV1,
    ReviewSourcePathStateV1, ReviewSourceRequestV1, RevisionListEntry, RevisionListOptions,
    RevisionListResult, RevisionOverview, RevisionOverviewsOptions, RevisionProjectionIdentity,
    RevisionProjectionRow, RevisionProjectionSummary, RevisionRecordInputs, RevisionSearchRecord,
    RevisionShowFilters, RevisionShowOptions, RevisionShowResult, RootCommitSpec, SearchRecord,
    SkippedRemoval, SnapshotContentState, SnapshotOrder, SnapshotSummaryCache,
    SnapshotSummaryCounts, StagedSpec, StoreFamily, StoreForgetOptions, StoreForgetResult,
    StoreIdentity, StoreIdentityOptions, StoreLinkOptions, StoreLinkPreview, StoreLinkResult,
    StoreListEntry, StoreListResult, StorePlacement, StoreSensitivityPathGroup,
    StoreStatusArtifactInventory, StoreStatusInventory, StoreStatusOptions, StoreStatusResult,
    StoreStatusRevisionObject, StoreStatusSensitivity, StoreStatusSensitivityExcludeGlob,
    StoreStatusSensitivityFinding, StoreUnlinkOptions, StoreUnlinkResult, SweepOutcome, SweptBlob,
    UnreachableVisibility, UnstagedSpec, ValidationAddOptions, ValidationAddResult,
    ValidationCheckDisposition, ValidationCheckView, ValidationContinuitySummary,
    ValidationContinuityView, ValidationListFilters, ValidationListOptions, ValidationListResult,
    WithdrawCommitOptions, WithdrawCommitResult, WithdrawRefOptions, WithdrawRefResult,
    WorktreeSourceStateV1, WorktreeSpec, apply_history_query, assert_change_revision_relation,
    associate_commit, associate_ref, build_haystack, build_revision_search_record,
    capture_change_revision, capture_review, capture_worktree_review, change_graph_token,
    change_reader_state_for_repo, change_replacement_redirect_diagnostic,
    classify_validation_continuity, commit_graph_stamp, compact_store,
    complete_public_read_attention_fallback_v1, count_new_since, create_change,
    current_assessment_includes_follow_up, default_history_page_projection,
    diagnose_ref_continuity, diffstat_from_files, dry_run_bulk_adoption, effective_integration_ref,
    enrich_liveness, event_history_search_record, explain_store_sensitivity, export_artifact,
    fetch_input_request, forget_family_store, history_base_projection, import_artifact,
    import_event, ingest_events, join_revision_to_change, land_commit, link_changes,
    link_store_to_family, list_associations, list_attention,
    list_attention_with_public_read_context, list_family_stores, list_input_requests,
    list_input_requests_with_public_read_context, list_observations,
    list_observations_with_public_read_context, list_revisions, list_units_for_ref,
    list_validation_checks, list_validation_checks_with_public_read_context, matches_query,
    migrate_bulk_adoption, migrate_store_to_common_dir, open_input_request, parse_search_query,
    parse_search_query_for, port_review_fact, preview_land_commit, preview_link_to_family,
    record_assessment, record_event_signature, record_observation, record_validation_check,
    redact_history_bodies, referenced_artifacts, remove_content, resolve_default_integration_ref,
    respond_input_request, restore_bulk_adoption_backup, review_history, review_source_binding,
    review_source_binding_from_shown, select_review_cursor, show_assessments,
    show_assessments_with_public_read_context, show_revision, show_revision_for_change_reader,
    show_revision_for_change_reader_ready, show_revision_for_inspector, show_revision_overviews,
    show_revision_with_public_read_context, stale_review_fact_count, store_identity, store_status,
    unlink_store_from_family, validate_review_cursor_for_write, validated_track_id,
    withdraw_change_revision_relation, withdraw_commit, withdraw_ref,
    withdraw_revision_from_change,
};
#[cfg(feature = "bench")]
pub(crate) use workflow::{
    activate_empty_store_for_qualification, carrier_target_full_scan_count,
    expected_empty_store_qualification_status, reset_carrier_target_full_scan_count,
};
pub(in crate::session) use workflow::{assessment, input_request, observation};

pub use crate::crypto::EventVerificationStatus;
