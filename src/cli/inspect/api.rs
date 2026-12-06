//! JSON payload builders for the inspector server.
//!
//! Each builder reuses a public `pointbreak::session` projection so the
//! inspector reads the store through the same validated path as the
//! corresponding `pointbreak` review read command, rather than parsing raw `.pointbreak/data/`
//! files. Errors are stringified so the server can surface them to the UI as
//! a JSON `error` body instead of crashing a connection thread.

#[cfg(any(target_os = "macos", windows))]
pub(super) mod enrolled;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, RwLock};

use mmdflux::graph::{Direction, Edge, Graph, Node};
use mmdflux::layout::{LaidOutGraph, LayoutOptions, layout_graph};
use pointbreak::documents::{
    ChangeDetailV1, ChangeDocumentFacadeV1, ChangeQueryUnavailableDocumentV1,
    ChangeRevisionDetailV1, FactFamilyStateV1, FactPortApplicabilityV1, FactPortPresentationV1,
    InspectFreshnessDocument, ReaderProfileDocumentV1, attention_presentation_for_change,
    review_snapshot_document, revision_show_document,
};
use pointbreak::git::git_commit_subjects;
use pointbreak::model::{
    ChangeId, EventId, ObjectId, ReviewEndpoint, ReviewFactPortId, RevisionId, RevisionRefV1,
    RevisionSource,
};
use pointbreak::session::event::{FactPortRelationV1, FactRefV1, GitProvenance, ReviewAssessment};
use pointbreak::session::{
    AUTHORITATIVE_REVISION_PAGE_PROFILE, AssessmentRecordStatus, AssessmentView, AttentionItem,
    AttentionListOptions, BaseHistoryProjection, BaseProjectionConfig, ChangeLifecycleV1,
    CurrentAssessmentStatus, DerivedAttention, DerivedAttentionRoute, DerivedChangeAccess,
    DerivedChangeOutcomeV1, DerivedHistoryAccess, DerivedHistoryLifecycleStatus,
    DerivedHistoryNewCount, DerivedHistoryPage, DerivedHistoryRoute, DerivedHistoryStatus,
    DerivedProjectionFailureCodeV1, DerivedRevisionDetail, DerivedRevisionDetailRoute,
    DerivedRevisionPage, DerivedRevisionPageRoute, DerivedThreads, DerivedThreadsRoute,
    DistinctValues, EventVerificationPolicy, ExactRevisionReadPlanV1, HistoryCursor, HistoryPage,
    HistoryQuery, InputRequestStatus, LivenessEnrichment, ObservationStatus, ObservationView,
    ProjectionDiagnostic, QueryDiagnostic, REVISION_PAGE_SCHEMA, ReviewHistoryEntry,
    RevisionCommitRangeView, RevisionListEntry, RevisionListOptions, RevisionOverview,
    RevisionOverviewsOptions, RevisionPageCursor, RevisionPageRequest, RevisionPageRequestError,
    RevisionShowOptions, RevisionShowResult, SessionState, SnapshotSummaryCache, StoreIdentity,
    StoreIdentityOptions, StrictChangeStampBinder, StrictChangeStampBindingV1, SupersessionView,
    TrustSet, ValidationContinuitySummary, ValidationContinuityView, apply_history_query,
    classify_validation_continuity, commit_graph_stamp, compare_event_instants, count_new_since,
    current_assessment_includes_follow_up, default_history_page_projection,
    diagnose_ref_continuity, effective_integration_ref, enrich_liveness, event_log_head_marker,
    history_base_projection, list_attention, list_revisions, parse_event_instant,
    read_bound_object_artifact, read_events_for_display, read_object_artifact,
    rebind_event_history_source_projection_stamp, revision_supersession_classification,
    show_revision_for_inspector, show_revision_overviews, stale_review_fact_count, store_identity,
};
use serde::Serialize;

use super::server::{ExactDocumentBodyCache, ExactDocumentKey, HighlightCache};

/// Result of a Change-capable `/api/v2` semantic route. The server owns the
/// status code; this layer owns the exact typed body and never wraps it in a
/// generic error envelope.
pub(super) enum ChangeV2Json {
    Ok(String),
    Unavailable(String),
    UpgradeRequired(String),
    Invalid(String),
    Stale(String),
    Retryable(String),
}

fn exact_document_cache_hit(
    cache: &RwLock<ExactDocumentBodyCache>,
    key: &ExactDocumentKey,
) -> Option<ChangeV2Json> {
    cache
        .read()
        .ok()
        .and_then(|cache| cache.get(key))
        .map(ChangeV2Json::Ok)
}

fn exact_document_cache_store(
    cache: &RwLock<ExactDocumentBodyCache>,
    key: ExactDocumentKey,
    body: String,
) -> ChangeV2Json {
    if exact_document_cache_eligible(&body)
        && let Ok(mut cache) = cache.write()
    {
        cache.put(key, body.clone());
    }
    ChangeV2Json::Ok(body)
}

/// One population predicate for both exact-document lanes and variants. It
/// admits only available, diagnostic-free response and captured-resource
/// carriers, with every fact and input-response body present and available.
pub(super) fn exact_document_cache_eligible(body: &str) -> bool {
    let Ok(document) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    if !available_document_carrier(&document) {
        return false;
    }
    if document.get("schema").and_then(serde_json::Value::as_str)
        == Some("pointbreak.review-revision-resource")
    {
        return true;
    }

    let Some(resource) = document.get("exactRevisionDocument") else {
        return false;
    };
    if !available_document_carrier(resource) {
        return false;
    }
    let Some(facts) = document
        .get("factPresentations")
        .and_then(serde_json::Value::as_array)
    else {
        return false;
    };
    if facts.iter().any(|fact| {
        fact.get("availability").and_then(serde_json::Value::as_str) != Some("available")
    }) {
        return false;
    }
    let Some(content_value) = document.get("factContentPresentations") else {
        return facts.is_empty();
    };
    let Some(content) = content_value.as_object() else {
        return false;
    };
    if content.len() != facts.len() {
        return false;
    }
    content.values().all(|fact| {
        fact.get("bodyContentState")
            .and_then(serde_json::Value::as_str)
            == Some("present")
            && fact
                .get("content")
                .and_then(|content| content.get("responses"))
                .and_then(serde_json::Value::as_array)
                .is_none_or(|responses| responses.iter().all(available_response_body))
    })
}

fn available_document_carrier(carrier: &serde_json::Value) -> bool {
    carrier
        .get("availability")
        .and_then(serde_json::Value::as_str)
        == Some("available")
        && carrier
            .get("diagnostics")
            .and_then(serde_json::Value::as_array)
            .is_some_and(Vec::is_empty)
}

fn available_response_body(response: &serde_json::Value) -> bool {
    response
        .get("bodyContentState")
        .and_then(serde_json::Value::as_str)
        == Some("present")
        && response
            .get("availability")
            .and_then(serde_json::Value::as_str)
            == Some("available")
}

fn derived_change_outcome_json<T>(
    outcome: DerivedChangeOutcomeV1<T>,
    ready: impl FnOnce(T) -> Result<ChangeV2Json, String>,
) -> Result<ChangeV2Json, String> {
    match outcome {
        DerivedChangeOutcomeV1::Ready(value) => ready(value),
        DerivedChangeOutcomeV1::AuthorityUnavailable(document) => serde_json::to_string(&document)
            .map(ChangeV2Json::Unavailable)
            .map_err(|error| error.to_string()),
        DerivedChangeOutcomeV1::AuthorityConflicted(document)
        | DerivedChangeOutcomeV1::AuthorityInvalid(document) => serde_json::to_string(&document)
            .map(ChangeV2Json::Unavailable)
            .map_err(|error| error.to_string()),
        DerivedChangeOutcomeV1::ReaderUpgradeRequired(document) => serde_json::to_string(&document)
            .map(ChangeV2Json::UpgradeRequired)
            .map_err(|error| error.to_string()),
        DerivedChangeOutcomeV1::ProjectionUnavailable(document)
            if document.code() == DerivedProjectionFailureCodeV1::ProjectionStale =>
        {
            Ok(ChangeV2Json::Stale(page_error_json(
                super::change_page::PageError::Stale,
            )))
        }
        DerivedChangeOutcomeV1::ProjectionUnavailable(document)
        | DerivedChangeOutcomeV1::Retryable(document) => serde_json::to_string(&document)
            .map(ChangeV2Json::Retryable)
            .map_err(|error| error.to_string()),
    }
}

pub(super) fn change_v2_profile_json(
    repo: &Path,
    access: &DerivedChangeAccess,
) -> Result<ChangeV2Json, String> {
    derived_change_outcome_json(
        access.profile().map_err(|error| error.to_string())?,
        |mut profile| {
            profile.commit_graph_stamp = freshness_commit_graph_stamp(repo);
            serde_json::to_string(&profile)
                .map(ChangeV2Json::Ok)
                .map_err(|error| error.to_string())
        },
    )
}

pub(super) fn changes_v2_json(
    access: &DerivedChangeAccess,
    query: Option<&str>,
    signer: &super::change_page::PageTokenSigner,
) -> Result<ChangeV2Json, String> {
    let request =
        match super::change_page::parse_signed(super::change_page::Lens::Changes, query, signer) {
            Ok(request) => request,
            Err(error) => return Ok(ChangeV2Json::Invalid(page_error_json(error))),
        };
    let derived_request = match request.derived_request() {
        Ok(request) => request,
        Err(error) => return Ok(ChangeV2Json::Invalid(page_error_json(error))),
    };
    derived_change_outcome_json(
        access
            .changes(&derived_request)
            .map_err(|error| error.to_string())?,
        |page| {
            let value = serde_json::to_value(page.document).map_err(|error| error.to_string())?;
            derived_page_json(value, &request, page.window.as_ref(), signer)
        },
    )
}

pub(super) fn event_history_v2_json(
    repo: &Path,
    access: &DerivedChangeAccess,
    query: Option<&str>,
    signer: &super::page_token::PageTokenSigner,
) -> Result<ChangeV2Json, String> {
    let request = match super::event_history_page::parse_signed(query, signer) {
        Ok(request) => request,
        Err(super::event_history_page::PageError::Invalid(message)) => {
            return Ok(ChangeV2Json::Invalid(event_history_error_json(
                "invalid_query",
                &message,
                false,
            )));
        }
    };
    let derived_request = match request.derived_request() {
        Ok(request) => request,
        Err(super::event_history_page::PageError::Invalid(message)) => {
            return Ok(ChangeV2Json::Invalid(event_history_error_json(
                "invalid_query",
                &message,
                false,
            )));
        }
    };
    let trust_set = crate::cli::common::discover_trust_set(repo);
    let outcome = match access.timeline(&derived_request, &trust_set) {
        Ok(outcome) => outcome,
        Err(pointbreak::error::ShoreError::WorkflowInputInvalid { reason }) => {
            return Ok(ChangeV2Json::Invalid(event_history_error_json(
                "invalid_query",
                &reason,
                false,
            )));
        }
        Err(error) => return Err(error.to_string()),
    };
    match outcome {
        DerivedChangeOutcomeV1::Ready(page) => {
            let document =
                match super::event_history_query::bind_derived_page(page, &request, signer) {
                    Ok(document) => document,
                    Err(super::event_history_query::ApplyError::Invalid(message)) => {
                        return Ok(ChangeV2Json::Invalid(event_history_error_json(
                            "invalid_query",
                            &message,
                            false,
                        )));
                    }
                    Err(super::event_history_query::ApplyError::Stale) => {
                        return Ok(ChangeV2Json::Stale(event_history_error_json(
                            "stale_projection",
                            "continuation belongs to a stale Timeline projection",
                            false,
                        )));
                    }
                };
            serde_json::to_string(&document)
                .map(ChangeV2Json::Ok)
                .map_err(|error| error.to_string())
        }
        DerivedChangeOutcomeV1::AuthorityUnavailable(document) => serde_json::to_string(&document)
            .map(ChangeV2Json::Unavailable)
            .map_err(|error| error.to_string()),
        DerivedChangeOutcomeV1::AuthorityConflicted(document)
        | DerivedChangeOutcomeV1::AuthorityInvalid(document) => serde_json::to_string(&document)
            .map(ChangeV2Json::Unavailable)
            .map_err(|error| error.to_string()),
        DerivedChangeOutcomeV1::ReaderUpgradeRequired(document) => serde_json::to_string(&document)
            .map(ChangeV2Json::UpgradeRequired)
            .map_err(|error| error.to_string()),
        DerivedChangeOutcomeV1::ProjectionUnavailable(document)
            if document.code() == DerivedProjectionFailureCodeV1::ProjectionStale =>
        {
            Ok(ChangeV2Json::Stale(event_history_error_json(
                "stale_projection",
                "continuation belongs to a stale Timeline projection",
                false,
            )))
        }
        DerivedChangeOutcomeV1::ProjectionUnavailable(document)
        | DerivedChangeOutcomeV1::Retryable(document) => serde_json::to_string(&document)
            .map(ChangeV2Json::Retryable)
            .map_err(|error| error.to_string()),
    }
}

pub(super) fn authoritative_event_history_v2_json(
    repo: &Path,
    cache: &super::server::ChangeReaderCache,
    stamp_binder: &StrictChangeStampBinder,
    query: Option<&str>,
    signer: &super::page_token::PageTokenSigner,
) -> Result<ChangeV2Json, String> {
    let request = match super::event_history_page::parse_signed(query, signer) {
        Ok(request) => request,
        Err(super::event_history_page::PageError::Invalid(message)) => {
            return Ok(ChangeV2Json::Invalid(event_history_error_json(
                "invalid_query",
                &message,
                false,
            )));
        }
    };
    let trust_set = crate::cli::common::discover_trust_set(repo);
    authoritative_event_history_v2_from_loaded(
        repo,
        request,
        signer,
        Some(stamp_binder),
        &trust_set,
        cache.load_timeline(repo, &trust_set),
    )
}

/// Finish a Timeline response after its signed request has passed the closed
/// parser. Keeping the load result as an argument preserves the route's
/// invalid-query-before-store-access guarantee while letting the cache-race
/// test prove that a real moving journal is rendered as a typed retry.
pub(super) fn authoritative_event_history_v2_from_loaded(
    _repo: &Path,
    request: super::event_history_page::Request,
    signer: &super::page_token::PageTokenSigner,
    stamp_binder: Option<&StrictChangeStampBinder>,
    trust_set: &TrustSet,
    loaded: Result<super::server::ChangeReaderGeneration, super::server::ChangeReaderLoadError>,
) -> Result<ChangeV2Json, String> {
    let generation = match loaded {
        Ok(generation) => generation,
        Err(super::server::ChangeReaderLoadError::MovingJournal) => {
            return Ok(ChangeV2Json::Retryable(event_history_error_json(
                "moving_journal",
                "Journal changed while the Timeline generation was loading; retry",
                true,
            )));
        }
        Err(super::server::ChangeReaderLoadError::ProjectionInvalid(document)) => {
            return serde_json::to_string(&document)
                .map(ChangeV2Json::Retryable)
                .map_err(|error| error.to_string());
        }
        Err(super::server::ChangeReaderLoadError::Other(message)) => return Err(message),
    };
    if let Some(unavailable) =
        ChangeQueryUnavailableDocumentV1::for_inspection(&generation.state.capability)
    {
        return serde_json::to_string(&unavailable)
            .map(ChangeV2Json::Unavailable)
            .map_err(|error| error.to_string());
    }
    let ready = generation
        .state
        .ready()
        .ok_or_else(|| "Change reader state has no complete semantic projection".to_owned())?;
    let mut document = generation
        .timeline
        .as_ref()
        .ok_or_else(|| "Change reader Timeline is unavailable".to_owned())?
        .as_ref()
        .clone();
    match bind_strict_change_stamp(stamp_binder, &generation.state, ready)? {
        StrictChangeStampBindingV1::Unavailable => {}
        StrictChangeStampBindingV1::Bound(stamp) => {
            document = rebind_event_history_source_projection_stamp(document, stamp, trust_set)
                .map_err(|error| error.to_string())?;
        }
        StrictChangeStampBindingV1::Moving => {
            return Ok(ChangeV2Json::Retryable(event_history_error_json(
                "moving_journal",
                "Change generation moved while the Timeline was binding; retry",
                true,
            )));
        }
    }
    match super::event_history_query::apply(document, &request, signer) {
        Ok(document) => serde_json::to_string(&document)
            .map(ChangeV2Json::Ok)
            .map_err(|error| error.to_string()),
        Err(super::event_history_query::ApplyError::Invalid(message)) => Ok(ChangeV2Json::Invalid(
            event_history_error_json("invalid_query", &message, false),
        )),
        Err(super::event_history_query::ApplyError::Stale) => {
            Ok(ChangeV2Json::Stale(event_history_error_json(
                "stale_projection",
                "continuation belongs to a stale Timeline projection",
                false,
            )))
        }
    }
}

fn event_history_error_json(code: &str, message: &str, retryable: bool) -> String {
    serde_json::json!({
        "schema": "pointbreak.inspect-event-history-error",
        "version": 1,
        "code": code,
        "message": message,
        "retryable": retryable,
    })
    .to_string()
}

pub(super) fn change_attention_v2_json(
    access: &DerivedChangeAccess,
    query: Option<&str>,
    signer: &super::change_page::PageTokenSigner,
) -> Result<ChangeV2Json, String> {
    let request = match super::change_page::parse_signed(
        super::change_page::Lens::Attention,
        query,
        signer,
    ) {
        Ok(request) => request,
        Err(error) => return Ok(ChangeV2Json::Invalid(page_error_json(error))),
    };
    let derived_request = match request.derived_request() {
        Ok(request) => request,
        Err(error) => return Ok(ChangeV2Json::Invalid(page_error_json(error))),
    };
    derived_change_outcome_json(
        access
            .attention(&derived_request)
            .map_err(|error| error.to_string())?,
        |page| {
            let mut value =
                serde_json::to_value(page.document).map_err(|error| error.to_string())?;
            merge_derived_attention_presentations(&mut value, page.attention_presentations)?;
            derived_page_json(value, &request, page.window.as_ref(), signer)
        },
    )
}

fn merge_derived_attention_presentations(
    value: &mut serde_json::Value,
    attention_presentations: BTreeMap<
        ChangeId,
        pointbreak::session::DerivedAttentionPresentationV1,
    >,
) -> Result<(), String> {
    if attention_presentations.is_empty() {
        return Ok(());
    }
    let presentations = value
        .get_mut("presentations")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or_else(|| "Inspector Attention document has no presentation map".to_owned())?;
    for (change_id, attention) in attention_presentations {
        let presentation = presentations
            .get_mut(change_id.as_str())
            .and_then(serde_json::Value::as_object_mut)
            .ok_or_else(|| {
                format!(
                    "Inspector Attention presentation missing for Change {}",
                    change_id.as_str()
                )
            })?;
        presentation.insert(
            "attention".to_owned(),
            serde_json::to_value(attention).map_err(|error| error.to_string())?,
        );
    }
    Ok(())
}

fn derived_page_json(
    document: serde_json::Value,
    request: &super::change_page::Request,
    window: Option<&pointbreak::session::DerivedChangePageWindowV1>,
    signer: &super::change_page::PageTokenSigner,
) -> Result<ChangeV2Json, String> {
    match request.apply_derived_window(document, window, signer) {
        Ok(value) => serde_json::to_string(&value)
            .map(ChangeV2Json::Ok)
            .map_err(|error| error.to_string()),
        Err(super::change_page::PageError::Invalid(message)) => Ok(ChangeV2Json::Invalid(
            page_error_json(super::change_page::PageError::Invalid(message)),
        )),
        Err(super::change_page::PageError::Stale) => Ok(ChangeV2Json::Stale(page_error_json(
            super::change_page::PageError::Stale,
        ))),
    }
}

fn page_error_json(error: super::change_page::PageError) -> String {
    let (code, message) = match error {
        super::change_page::PageError::Invalid(message) => ("invalid_query", message),
        super::change_page::PageError::Stale => (
            "stale_projection",
            "continuation belongs to a stale projection".to_owned(),
        ),
    };
    serde_json::json!({"schema":"pointbreak.inspect-change-page-error","version":1,"code":code,"message":message}).to_string()
}

pub(super) fn exact_selection_error_json(message: &str) -> String {
    serde_json::json!({
        "schema": "pointbreak.inspect-change-selection-error",
        "version": 1,
        "code": "invalid_exact_selection",
        "message": message,
    })
    .to_string()
}

pub(super) fn authoritative_change_v2_profile_json(
    repo: &Path,
    cache: &super::server::ChangeReaderCache,
) -> Result<String, String> {
    let generation = cache.load_state(repo).map_err(|error| error.to_string())?;
    let mut profile = ReaderProfileDocumentV1::from(&generation.state.capability);
    profile.commit_graph_stamp = freshness_commit_graph_stamp(repo);
    serde_json::to_string(&profile).map_err(|error| error.to_string())
}

/// `stamp_binder` is `None` for the explicit-off profile (the page carries the
/// authoritative stamp) and the process binder for an elected read while the
/// derived profile is active, so an elected page carries the same generation
/// stamp as the derived lane whenever a current generation exists and its
/// continuation tokens stay interchangeable with default requests.
pub(super) fn authoritative_changes_v2_json(
    repo: &Path,
    cache: &super::server::ChangeReaderCache,
    stamp_binder: Option<&StrictChangeStampBinder>,
    query: Option<&str>,
    signer: &super::change_page::PageTokenSigner,
) -> Result<ChangeV2Json, String> {
    let request =
        match super::change_page::parse_signed(super::change_page::Lens::Changes, query, signer) {
            Ok(request) => request,
            Err(error) => return Ok(ChangeV2Json::Invalid(page_error_json(error))),
        };
    with_change_v2_outcome(repo, cache, stamp_binder, |facade, _| {
        let document = facade
            .list_document_for_inspector_with_presentations()
            .map_err(|error| error.to_string())?;
        authoritative_paged_change_json(document, request, signer)
    })
}

/// See `authoritative_changes_v2_json` for the `stamp_binder` contract.
pub(super) fn authoritative_change_attention_v2_json(
    repo: &Path,
    cache: &super::server::ChangeReaderCache,
    stamp_binder: Option<&StrictChangeStampBinder>,
    query: Option<&str>,
    signer: &super::change_page::PageTokenSigner,
) -> Result<ChangeV2Json, String> {
    let request = match super::change_page::parse_signed(
        super::change_page::Lens::Attention,
        query,
        signer,
    ) {
        Ok(request) => request,
        Err(error) => return Ok(ChangeV2Json::Invalid(page_error_json(error))),
    };
    with_change_v2_outcome(repo, cache, stamp_binder, |facade, _| {
        let document = facade
            .attention_document_with_presentations(true)
            .map_err(|error| error.to_string())?;
        let mut value = serde_json::to_value(document).map_err(|error| error.to_string())?;
        enrich_authoritative_change_attention_presentations(&mut value, facade)?;
        authoritative_paged_change_json(value, request, signer)
    })
}

fn enrich_authoritative_change_attention_presentations(
    value: &mut serde_json::Value,
    facade: &ChangeDocumentFacadeV1,
) -> Result<(), String> {
    let changes = value
        .get("changes")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "Inspector Attention document has no Change array".to_owned())?;
    let change_ids = changes
        .iter()
        .map(|change| {
            change
                .get("changeId")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| "Inspector Attention summary has no Change identity".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Empty presentation maps are intentionally omitted from the wire shape.
    // With no visible Changes there is nothing to enrich or validate.
    if change_ids.is_empty() {
        return Ok(());
    }
    let presentations = value
        .get_mut("presentations")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or_else(|| "Inspector Attention document has no presentation map".to_owned())?;
    for change_id in change_ids {
        let detail = facade
            .detail_document(&ChangeId::new(change_id.clone()))
            .map_err(|error| error.to_string())?;
        if detail.detail.summary.lifecycle == ChangeLifecycleV1::Accepted {
            return Err("accepted Change leaked into the Attention lens".to_owned());
        }
        let presentation = presentations
            .get_mut(&change_id)
            .and_then(serde_json::Value::as_object_mut)
            .ok_or_else(|| {
                format!("Inspector Attention presentation missing for Change {change_id}")
            })?;
        presentation.insert(
            "attention".to_owned(),
            serde_json::to_value(
                attention_presentation_for_change(&detail.detail)
                    .map_err(|error| error.to_string())?,
            )
            .map_err(|error| error.to_string())?,
        );
    }
    Ok(())
}

fn authoritative_paged_change_json(
    document: impl Serialize,
    request: super::change_page::Request,
    signer: &super::change_page::PageTokenSigner,
) -> Result<ChangeV2Json, String> {
    match request {
        super::change_page::Request::Bare => serde_json::to_string(&document)
            .map(ChangeV2Json::Ok)
            .map_err(|error| error.to_string()),
        super::change_page::Request::Bounded(query) => {
            let value = serde_json::to_value(document).map_err(|error| error.to_string())?;
            match super::change_page::apply_signed(value, *query, signer) {
                Ok(value) => serde_json::to_string(&value)
                    .map(ChangeV2Json::Ok)
                    .map_err(|error| error.to_string()),
                Err(super::change_page::PageError::Invalid(message)) => Ok(ChangeV2Json::Invalid(
                    page_error_json(super::change_page::PageError::Invalid(message)),
                )),
                Err(super::change_page::PageError::Stale) => Ok(ChangeV2Json::Stale(
                    page_error_json(super::change_page::PageError::Stale),
                )),
            }
        }
    }
}

pub(super) fn change_detail_v2_json(
    repo: &Path,
    cache: &super::server::ChangeReaderCache,
    stamp_binder: &StrictChangeStampBinder,
    change_id: &str,
) -> Result<ChangeV2Json, String> {
    with_change_v2(repo, cache, Some(stamp_binder), |facade, _| {
        let document = facade
            .detail_document(&ChangeId::new(change_id))
            .map_err(|error| error.to_string())?;
        let graph = change_revision_graph(&document.detail)?;
        let mut value = serde_json::to_value(document).map_err(|error| error.to_string())?;
        if let Some(graph) = graph {
            splice_inspector_presentation(&mut value, "revisionGraph", graph)?;
        }
        serde_json::to_string(&value).map_err(|error| error.to_string())
    })
}

pub(super) fn derived_change_detail_v2_json(
    access: &DerivedChangeAccess,
    change_id: &str,
) -> Result<ChangeV2Json, String> {
    derived_change_outcome_json(
        access
            .review_generation_detail_document(&ChangeId::new(change_id))
            .map_err(|error| error.to_string())?,
        |document| {
            let graph = change_revision_graph(&document.detail)?;
            let mut value = serde_json::to_value(document).map_err(|error| error.to_string())?;
            if let Some(graph) = graph {
                splice_inspector_presentation(&mut value, "revisionGraph", graph)?;
            }
            serde_json::to_string(&value)
                .map(ChangeV2Json::Ok)
                .map_err(|error| error.to_string())
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn change_revision_v2_json(
    repo: &Path,
    cache: &super::server::ChangeReaderCache,
    stamp_binder: &StrictChangeStampBinder,
    exact_documents: &RwLock<ExactDocumentBodyCache>,
    change_id: &str,
    revision_id: &str,
    artifact_hash: &str,
    resource_only: bool,
) -> Result<ChangeV2Json, String> {
    with_change_v2_outcome(repo, cache, Some(stamp_binder), |facade, ready| {
        let change_id = ChangeId::new(change_id);
        let exact = match crate::cli::change::exact_ref(
            ready,
            &change_id,
            &RevisionId::new(revision_id),
            artifact_hash,
        ) {
            Ok(exact) => exact,
            Err(error) => {
                return Ok(ChangeV2Json::Invalid(exact_selection_error_json(
                    &error.to_string(),
                )));
            }
        };
        let key = ExactDocumentKey::new(
            change_id.as_str(),
            revision_id,
            artifact_hash,
            resource_only,
            facade.projection_stamp(),
        );
        if let Some(hit) = exact_document_cache_hit(exact_documents, &key) {
            return Ok(hit);
        }
        let mut exact_read = if resource_only {
            crate::cli::change::build_exact_read(repo, ready, &exact, true)
        } else {
            crate::cli::change::build_contextual_exact_read(
                repo, ready, facade, &change_id, &exact, true,
            )
        }
        .map_err(|error| error.to_string())?;
        exact_read.resource = exact_read
            .resource
            .with_projection_stamp(facade.projection_stamp().to_owned());
        let body = if resource_only {
            serde_json::to_string(&exact_read.resource).map_err(|error| error.to_string())?
        } else {
            let fact_relationships = exact_read.fact_relationships.clone();
            let document = facade
                .contextual_revision_document_with_fact_content(
                    &change_id,
                    &exact,
                    exact_read.resource,
                    exact_read.facts,
                    exact_read.associations,
                    exact_read.fact_content,
                )
                .map_err(|error| error.to_string())?;
            let graph = fact_relationship_graph(&document.document.detail, &fact_relationships)?;
            let mut value = serde_json::to_value(document).map_err(|error| error.to_string())?;
            if let Some(graph) = graph {
                splice_inspector_presentation(&mut value, "factGraph", graph)?;
            }
            serde_json::to_string(&value).map_err(|error| error.to_string())?
        };
        Ok(exact_document_cache_store(exact_documents, key, body))
    })
}

pub(super) fn derived_change_revision_v2_json(
    access: &DerivedChangeAccess,
    exact_documents: &RwLock<ExactDocumentBodyCache>,
    change_id: &str,
    revision_id: &str,
    artifact_hash: &str,
    resource_only: bool,
) -> Result<ChangeV2Json, String> {
    derived_change_outcome_json(
        access
            .review_generation()
            .map_err(|error| error.to_string())?,
        |generation| {
            let change_id = ChangeId::new(change_id);
            let exact = match crate::cli::change::exact_ref_from_projections(
                generation.projection(),
                generation.document_projection(),
                &change_id,
                &RevisionId::new(revision_id),
                artifact_hash,
            ) {
                Ok(exact) => exact,
                Err(error) => {
                    return Ok(ChangeV2Json::Invalid(exact_selection_error_json(
                        &error.to_string(),
                    )));
                }
            };
            let key = ExactDocumentKey::new(
                change_id.as_str(),
                revision_id,
                artifact_hash,
                resource_only,
                generation.stamp(),
            );
            if let Some(hit) = exact_document_cache_hit(exact_documents, &key) {
                return Ok(hit);
            }
            derived_change_outcome_json(
                access
                    .exact_revision_session(&change_id)
                    .map_err(|error| error.to_string())?,
                |session| {
                    if let Some(outcome) = derived_checkpoint_mismatch(
                        generation.checkpoint_sha256(),
                        session.checkpoint_sha256(),
                    ) {
                        return Ok(outcome);
                    }
                    derived_change_outcome_json(
                        session
                            .read(&ExactRevisionReadPlanV1 {
                                revisions: vec![exact.clone()],
                                include_body: true,
                                read_for_display: true,
                                fact_port_context: (!resource_only).then(|| exact.clone()),
                            })
                            .map_err(|error| error.to_string())?,
                        |read| {
                            let mut exact_read = if resource_only {
                                let result = read.result(&exact).ok_or_else(|| {
                                    "derived exact read did not include the selected Revision"
                                        .to_owned()
                                })?;
                                crate::cli::change::exact_read_from_shown(result, &exact, true)
                            } else {
                                crate::cli::change::contextual_exact_read_from_derived(
                                    &read, &change_id, &exact, true,
                                )
                            }
                            .map_err(|error| error.to_string())?;
                            exact_read.resource = exact_read
                                .resource
                                .with_projection_stamp(generation.stamp().to_owned());
                            let body = if resource_only {
                                serde_json::to_string(&exact_read.resource)
                                    .map_err(|error| error.to_string())?
                            } else {
                                let fact_relationships = exact_read.fact_relationships.clone();
                                let facade = read
                                    .facade()
                                    .clone()
                                    .with_generation_stamp(generation.stamp().to_owned())
                                    .map_err(|error| error.to_string())?;
                                let document = facade
                                    .contextual_revision_document_with_fact_content(
                                        &change_id,
                                        &exact,
                                        exact_read.resource,
                                        exact_read.facts,
                                        exact_read.associations,
                                        exact_read.fact_content,
                                    )
                                    .map_err(|error| error.to_string())?;
                                let graph = fact_relationship_graph(
                                    &document.document.detail,
                                    &fact_relationships,
                                )?;
                                let mut value = serde_json::to_value(document)
                                    .map_err(|error| error.to_string())?;
                                if let Some(graph) = graph {
                                    splice_inspector_presentation(&mut value, "factGraph", graph)?;
                                }
                                serde_json::to_string(&value).map_err(|error| error.to_string())?
                            };
                            Ok(exact_document_cache_store(exact_documents, key, body))
                        },
                    )
                },
            )
        },
    )
}

fn derived_checkpoint_mismatch(
    generation_checkpoint: &str,
    session_checkpoint: &str,
) -> Option<ChangeV2Json> {
    (generation_checkpoint != session_checkpoint)
        .then(|| ChangeV2Json::Retryable(derived_change_generation_moved_error_json()))
}

fn derived_change_generation_moved_error_json() -> String {
    serde_json::json!({
        "schema": "pointbreak.inspect-change-projection-error",
        "version": 1,
        "code": "projection_unstable",
        "message": "derived Change generation moved between stamp and content acquisition; retry",
        "retryable": true,
    })
    .to_string()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn change_interdiff_v2_json(
    repo: &Path,
    cache: &super::server::ChangeReaderCache,
    stamp_binder: &StrictChangeStampBinder,
    change_id: &str,
    from_revision_id: &str,
    from_artifact_hash: &str,
    to_revision_id: &str,
    to_artifact_hash: &str,
) -> Result<ChangeV2Json, String> {
    with_change_v2_outcome(repo, cache, Some(stamp_binder), |facade, ready| {
        let change_id = ChangeId::new(change_id);
        for (revision_id, artifact_hash) in [
            (from_revision_id, from_artifact_hash),
            (to_revision_id, to_artifact_hash),
        ] {
            if let Err(error) = crate::cli::change::exact_ref(
                ready,
                &change_id,
                &RevisionId::new(revision_id),
                artifact_hash,
            ) {
                return Ok(ChangeV2Json::Invalid(exact_selection_error_json(
                    &error.to_string(),
                )));
            }
        }
        let document = crate::cli::change::build_interdiff(
            ready,
            &change_id,
            &RevisionId::new(from_revision_id),
            from_artifact_hash,
            &RevisionId::new(to_revision_id),
            to_artifact_hash,
        )
        .map_err(|error| error.to_string())?
        .with_projection_stamp(facade.projection_stamp().to_owned());
        serde_json::to_string(&document)
            .map(ChangeV2Json::Ok)
            .map_err(|error| error.to_string())
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn derived_change_interdiff_v2_json(
    access: &DerivedChangeAccess,
    change_id: &str,
    from_revision_id: &str,
    from_artifact_hash: &str,
    to_revision_id: &str,
    to_artifact_hash: &str,
) -> Result<ChangeV2Json, String> {
    derived_change_outcome_json(
        access
            .review_generation()
            .map_err(|error| error.to_string())?,
        |generation| {
            let change_id = ChangeId::new(change_id);
            for (revision_id, artifact_hash) in [
                (from_revision_id, from_artifact_hash),
                (to_revision_id, to_artifact_hash),
            ] {
                if let Err(error) = crate::cli::change::exact_ref_from_projections(
                    generation.projection(),
                    generation.document_projection(),
                    &change_id,
                    &RevisionId::new(revision_id),
                    artifact_hash,
                ) {
                    return Ok(ChangeV2Json::Invalid(exact_selection_error_json(
                        &error.to_string(),
                    )));
                }
            }
            let document = crate::cli::change::build_interdiff_from_projections(
                generation.projection(),
                generation.document_projection(),
                &change_id,
                &RevisionId::new(from_revision_id),
                from_artifact_hash,
                &RevisionId::new(to_revision_id),
                to_artifact_hash,
            )
            .map_err(|error| error.to_string())?
            .with_projection_stamp(generation.stamp().to_owned());
            serde_json::to_string(&document)
                .map(ChangeV2Json::Ok)
                .map_err(|error| error.to_string())
        },
    )
}

fn with_change_v2(
    repo: &Path,
    cache: &super::server::ChangeReaderCache,
    stamp_binder: Option<&StrictChangeStampBinder>,
    build: impl FnOnce(
        &ChangeDocumentFacadeV1,
        &pointbreak::session::ChangeReaderReadyV1,
    ) -> Result<String, String>,
) -> Result<ChangeV2Json, String> {
    with_change_v2_outcome(repo, cache, stamp_binder, |facade, ready| {
        build(facade, ready).map(ChangeV2Json::Ok)
    })
}

fn with_change_v2_outcome(
    repo: &Path,
    cache: &super::server::ChangeReaderCache,
    stamp_binder: Option<&StrictChangeStampBinder>,
    build: impl FnOnce(
        &ChangeDocumentFacadeV1,
        &pointbreak::session::ChangeReaderReadyV1,
    ) -> Result<ChangeV2Json, String>,
) -> Result<ChangeV2Json, String> {
    with_change_v2_outcome_from_loaded(cache.load_changes(repo), stamp_binder, build)
}

pub(super) fn with_change_v2_outcome_from_loaded(
    loaded: Result<super::server::ChangeReaderGeneration, super::server::ChangeReaderLoadError>,
    stamp_binder: Option<&StrictChangeStampBinder>,
    build: impl FnOnce(
        &ChangeDocumentFacadeV1,
        &pointbreak::session::ChangeReaderReadyV1,
    ) -> Result<ChangeV2Json, String>,
) -> Result<ChangeV2Json, String> {
    let generation = match loaded {
        Ok(generation) => generation,
        Err(super::server::ChangeReaderLoadError::MovingJournal) => {
            return Ok(ChangeV2Json::Retryable(event_history_error_json(
                "moving_journal",
                "Journal changed while the Timeline generation was loading; retry",
                true,
            )));
        }
        Err(super::server::ChangeReaderLoadError::ProjectionInvalid(document)) => {
            return serde_json::to_string(&document)
                .map(ChangeV2Json::Retryable)
                .map_err(|error| error.to_string());
        }
        Err(super::server::ChangeReaderLoadError::Other(message)) => return Err(message),
    };
    if let Some(unavailable) =
        ChangeQueryUnavailableDocumentV1::for_inspection(&generation.state.capability)
    {
        return serde_json::to_string(&unavailable)
            .map(ChangeV2Json::Unavailable)
            .map_err(|error| error.to_string());
    }
    let ready = generation
        .state
        .ready()
        .ok_or_else(|| "Change reader state has no complete semantic projection".to_owned())?;
    let mut facade = generation
        .presentation
        .as_ref()
        .ok_or_else(|| "Change reader presentation is unavailable".to_owned())?
        .change_document_facade()
        .clone();
    match bind_strict_change_stamp(stamp_binder, &generation.state, ready)? {
        StrictChangeStampBindingV1::Unavailable => {}
        StrictChangeStampBindingV1::Bound(stamp) => {
            facade = facade
                .with_generation_stamp(stamp)
                .map_err(|error| error.to_string())?;
        }
        StrictChangeStampBindingV1::Moving => {
            return Ok(ChangeV2Json::Retryable(
                strict_change_stamp_moving_error_json(),
            ));
        }
    }
    build(&facade, ready)
}

fn bind_strict_change_stamp(
    stamp_binder: Option<&StrictChangeStampBinder>,
    state: &pointbreak::session::ChangeReaderStateV1,
    ready: &pointbreak::session::ChangeReaderReadyV1,
) -> Result<StrictChangeStampBindingV1, String> {
    let Some(stamp_binder) = stamp_binder else {
        return Ok(StrictChangeStampBindingV1::Unavailable);
    };
    stamp_binder
        .bind(
            &state.capability.cursor,
            &ready.projection,
            &ready.document_projection,
        )
        .map_err(|error| error.to_string())
}

fn strict_change_stamp_moving_error_json() -> String {
    serde_json::json!({
        "schema": "pointbreak.inspect-change-projection-error",
        "version": 1,
        "code": "projection_unstable",
        "message": "Change generation moved while strict content was binding; retry",
        "retryable": true,
    })
    .to_string()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HistoryPayload {
    schema: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    event_set_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    projection_stamp: Option<String>,
    event_count: usize,
    history_count: usize,
    entries: Vec<ReviewHistoryEntry>,
    /// Per-event-type counts under the active `q`/`track`/`object` query but
    /// EXCLUDING the `type` page filter — the timeline's type-toggle numbers
    /// (INV-3). Additive, always present.
    facets: BTreeMap<String, usize>,
    /// The full filtered size (post-`type`), so the virtualized scrollbar is sized
    /// without transferring every row. Additive, always present.
    match_count: usize,
    /// The returned window's start index in the filtered set, for the sparse
    /// virtual list. Additive, always present.
    offset: usize,
    /// The located index of an `at=<eventId>` request within the filtered set, so
    /// reveal / deep-link can fetch-to-reveal an off-page target. Present only for
    /// an `at` request.
    #[serde(skip_serializing_if = "Option::is_none")]
    match_index: Option<usize>,
    diagnostics: Vec<ProjectionDiagnostic>,
    /// Parse diagnostics for the applied `q` (deprecation hints on a 200) — a
    /// sibling of the store-integrity `diagnostics`, never mixed in.
    query_notices: Vec<QueryDiagnostic>,
    /// Store-wide completion vocabulary — always the unfiltered base's values,
    /// never the matched set's. Additive, always present.
    distinct_values: DistinctValues,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HistoryNewCountPayload {
    schema: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    projection_stamp: Option<String>,
    new_count: usize,
}

pub(super) enum RoutedJson {
    Ok(String),
    Unavailable(DerivedHistoryStatus),
    RestartRequired,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DerivedAccessStatusPayload {
    schema: &'static str,
    version: u8,
    #[serde(flatten)]
    lifecycle: DerivedHistoryLifecycleStatus,
    serving_current: bool,
    fallback_in_flight: bool,
    actions: Vec<&'static str>,
}

/// Serialize the recovery plane independently from data-generation
/// availability. A corrupt or unreadable sidecar is represented by typed
/// `unavailable` state in a successful document, so the shell can always
/// explain what happened and offer only actions that are currently valid.
pub(super) fn derived_access_status_json(
    derived: &DerivedHistoryAccess,
    fallback_in_flight: bool,
) -> Result<String, String> {
    // Observation only: neither producer starts the worker, installs a reader
    // or moves disposable state aside. The same document answers the POST
    // retry/cancel control routes after they have acted on the worker.
    let serving_current = derived.observe_serving_current();
    let lifecycle = derived.lifecycle_status();
    let mut actions = Vec::new();
    if lifecycle.active && !serving_current {
        if lifecycle.rebuild_in_flight {
            actions.push("wait");
        }
        actions.push("authoritative_fallback");
        actions.push(if lifecycle.rebuild_in_flight {
            "cancel"
        } else {
            "retry"
        });
    }
    serde_json::to_string(&DerivedAccessStatusPayload {
        schema: "pointbreak.inspect-derived-access-status",
        version: 1,
        lifecycle,
        serving_current,
        fallback_in_flight,
        actions,
    })
    .map_err(|error| error.to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RevisionsPayload {
    schema: &'static str,
    event_set_hash: Option<String>,
    projection_stamp: Option<String>,
    event_count: usize,
    revision_count: usize,
    entries: Vec<RevisionEntryDocument>,
    diagnostics: Vec<ProjectionDiagnostic>,
    as_of: String,
    next: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ThreadsPayload {
    schema: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    event_set_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    projection_stamp: Option<String>,
    event_count: usize,
    thread_count: usize,
    threads: Vec<ThreadDocument>,
    /// Forward supersession edges (revision -> the revisions it directly
    /// supersedes), so the inspector can render the DAG and a supersedes chip on
    /// the capture row. Only revisions that supersede something appear.
    supersedes: BTreeMap<String, Vec<String>>,
    /// Reverse supersession edges (revision -> the revisions that directly
    /// supersede it), so a fact on a superseded revision can name *all* of its
    /// superseding successors. Only superseded revisions appear.
    superseded_by: BTreeMap<String, Vec<String>>,
    /// Per-revision supersession classification (head / superseded / isolated +
    /// its direct superseders/predecessors), so the client reads a field instead
    /// of re-deriving head/superseded status from the edge maps every render. An
    /// advisory readback: a fork classifies both competing heads as `head`, no
    /// winner.
    revision_classification: BTreeMap<String, RevisionClassification>,
    diagnostics: Vec<ProjectionDiagnostic>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AttentionPayload {
    schema: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    event_set_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    projection_stamp: Option<String>,
    event_count: usize,
    items: Vec<AttentionItem>,
    diagnostics: Vec<ProjectionDiagnostic>,
}

/// The supersession standing of one revision, derived from the projection.
/// `state` is `head` (a current head that supersedes at least one predecessor),
/// `superseded` (named by at least one successor), or `isolated` (a lone root —
/// a current head with no incident edges either way).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RevisionClassification {
    state: &'static str,
    superseded_by: Vec<String>,
    supersedes: Vec<String>,
}

/// One supersession thread (the connected component of the supersession graph —
/// the engagement, labeled domain-side). Fork-tolerant: `heads` carries every
/// competing head, never a null head.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ThreadDocument {
    revisions: Vec<String>,
    heads: Vec<String>,
    superseded: Vec<String>,
    /// `true` when the thread has more than one current head (a fork).
    competing: bool,
    /// The server-laid graph geometry for this thread (node centers + routed
    /// edge polylines + bounds), so the client is a thin SVG painter. Additive.
    laid_out: ThreadLayout,
}

/// Server-computed supersession-DAG geometry for one thread, normalized to a
/// `(0,0)` top-left so the client paints into `viewBox="0 0 w h"` with no
/// clipping. Topology is the contract; exact pixels are the pinned engine's.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ThreadLayout {
    nodes: Vec<LaidOutNodeWire>,
    edges: Vec<LaidOutEdgeWire>,
    bounds: LayoutBounds,
}

/// One laid-out revision node: `x,y` is the box CENTER (not a corner), `w,h` its
/// size; `isHead`/`isSuperseded` come from the projection, never from the engine.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LaidOutNodeWire {
    id: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    is_head: bool,
    is_superseded: bool,
}

/// One routed supersession edge: `from` SUPERSEDES `to`; `path` is the routed
/// polyline. The client orients the arrowhead by the from/to node centers, so the
/// engine's cycle-removal `is_backward` flag is intentionally not surfaced here.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LaidOutEdgeWire {
    from: String,
    to: String,
    path: Vec<[f64; 2]>,
    /// The fact relation this edge encodes (`"replaces"` / `"supersedes"`); the
    /// tagged-edge model that lets a later fact edge kind slot in. Revision edges
    /// carry `None`, so the `/api/threads` wire is byte-identical.
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LayoutBounds {
    w: f64,
    h: f64,
}

/// Non-durable, Inspector-private geometry over the authoritative Change
/// relationship document. Effective state and unresolved claims remain
/// structurally separate so a client never promotes a claim into topology.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChangeRevisionGraphPresentation {
    nodes: Vec<ChangeRevisionGraphNode>,
    effective_supersedes: Vec<ChangeRevisionGraphEffectiveEdge>,
    pending_or_conflicting_claims: Vec<ChangeRevisionGraphClaimEdge>,
    bounds: LayoutBounds,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    diagnostics: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChangeRevisionGraphNode {
    id: String,
    revision: RevisionRefV1,
    display_label: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    is_current: bool,
    is_member: bool,
    context_availability: InspectorGraphContextAvailability,
    #[serde(skip_serializing_if = "Option::is_none")]
    activation_revision: Option<RevisionRefV1>,
}

/// Whether a relationship node has an exact contextual reader target on the
/// enclosing Change surface. Relationship documents can honestly name exact
/// Revisions and facts that are not members/materialized context; those nodes
/// remain useful evidence but must not be presented as dead navigation.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum InspectorGraphContextAvailability {
    Available,
    RelationshipContextOnly,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChangeRevisionGraphEffectiveEdge {
    from: String,
    to: String,
    successor: RevisionRefV1,
    predecessor: RevisionRefV1,
    path: Vec<[f64; 2]>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChangeRevisionGraphClaimEdge {
    claim_id: String,
    from: String,
    to: String,
    successor: RevisionRefV1,
    predecessor: RevisionRefV1,
    path: Vec<[f64; 2]>,
    diagnostics: Vec<String>,
}

/// One exact fact or exact Revision anchor in the contextual fact graph.
/// Revision anchors are used only when a fact port deliberately has no target
/// fact; the exact Revision identity is still never reduced to a bare id.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FactRelationshipGraphNode {
    id: String,
    kind: &'static str,
    revision: RevisionRefV1,
    display_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fact_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    family: Option<String>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    context_availability: InspectorGraphContextAvailability,
    #[serde(skip_serializing_if = "Option::is_none")]
    activation_revision: Option<RevisionRefV1>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FactRelationshipEdge {
    from: String,
    to: String,
    origin_revision: RevisionRefV1,
    from_fact_id: String,
    to_fact_id: String,
    path: Vec<[f64; 2]>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FactPortRelationshipEdge {
    port_id: ReviewFactPortId,
    from: String,
    to: String,
    origin_revision: RevisionRefV1,
    origin_fact: FactRefV1,
    target_revision: RevisionRefV1,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_fact: Option<FactRefV1>,
    relation: FactPortRelationV1,
    applicability: FactPortApplicabilityV1,
    path: Vec<[f64; 2]>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    diagnostics: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FactRelationshipGraphPresentation {
    nodes: Vec<FactRelationshipGraphNode>,
    observation_supersedes: Vec<FactRelationshipEdge>,
    assessment_replaces: Vec<FactRelationshipEdge>,
    fact_ports: Vec<FactPortRelationshipEdge>,
    bounds: LayoutBounds,
}

fn exact_revision_graph_key(revision: &RevisionRefV1) -> String {
    format!(
        "revision:{}@{}",
        revision.revision_id.as_str(),
        revision.object_artifact_content_hash
    )
}

fn exact_fact_graph_key(revision: &RevisionRefV1, family: &str, fact_id: &str) -> String {
    format!(
        "fact:{}@{}:{family}:{fact_id}",
        revision.revision_id.as_str(),
        revision.object_artifact_content_hash
    )
}

fn fact_ref_parts(reference: &FactRefV1) -> (&'static str, &str) {
    match reference {
        FactRefV1::Observation { observation_id } => ("observation", observation_id.as_str()),
        FactRefV1::InputRequest { input_request_id } => {
            ("input_request", input_request_id.as_str())
        }
    }
}

fn laid_out_paths(layout: &ThreadLayout) -> BTreeMap<(String, String), Vec<[f64; 2]>> {
    layout
        .edges
        .iter()
        .map(|edge| ((edge.from.clone(), edge.to.clone()), edge.path.clone()))
        .collect()
}

fn change_revision_graph(
    detail: &ChangeDetailV1,
) -> Result<Option<ChangeRevisionGraphPresentation>, String> {
    let member_keys = detail
        .member_revisions
        .iter()
        .map(|member| exact_revision_graph_key(&member.revision))
        .collect::<BTreeSet<_>>();
    let current_keys = detail
        .current_revision_refs
        .iter()
        .map(exact_revision_graph_key)
        .collect::<BTreeSet<_>>();
    let mut exact = BTreeMap::<String, RevisionRefV1>::new();
    for member in &detail.member_revisions {
        exact.insert(
            exact_revision_graph_key(&member.revision),
            member.revision.clone(),
        );
    }
    for claim in &detail.pending_or_conflicting_edges {
        for revision in [&claim.successor, &claim.predecessor] {
            exact
                .entry(exact_revision_graph_key(revision))
                .or_insert_with(|| revision.clone());
        }
    }
    if exact.is_empty() {
        return Ok(None);
    }
    let superseded = detail
        .effective_supersedes
        .iter()
        .map(|(_, predecessor)| exact_revision_graph_key(predecessor))
        .collect::<BTreeSet<_>>();
    let display_labels = exact
        .iter()
        .map(|(id, revision)| {
            (
                id.clone(),
                change_revision_graph_node_label(
                    revision.revision_id.as_str(),
                    current_keys.contains(id),
                    member_keys.contains(id),
                ),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let nodes = exact
        .keys()
        .map(|id| SupersessionLayoutNode {
            id: id.clone(),
            label: display_labels[id].clone(),
            is_head: current_keys.contains(id),
            is_superseded: superseded.contains(id),
        })
        .collect::<Vec<_>>();
    let mut topology = BTreeSet::<(String, String)>::new();
    for (successor, predecessor) in &detail.effective_supersedes {
        topology.insert((
            exact_revision_graph_key(successor),
            exact_revision_graph_key(predecessor),
        ));
    }
    for claim in &detail.pending_or_conflicting_edges {
        topology.insert((
            exact_revision_graph_key(&claim.successor),
            exact_revision_graph_key(&claim.predecessor),
        ));
    }
    let layout_edges = topology
        .into_iter()
        .map(|(from, to)| SupersessionLayoutEdge {
            from,
            to,
            kind: None,
        })
        .collect::<Vec<_>>();
    let layout = layout_supersession_graph(&nodes, &layout_edges)?;
    let paths = laid_out_paths(&layout);
    let graph_nodes = layout
        .nodes
        .iter()
        .map(|node| ChangeRevisionGraphNode {
            id: node.id.clone(),
            revision: exact[&node.id].clone(),
            display_label: display_labels[&node.id].clone(),
            x: node.x,
            y: node.y,
            w: node.w,
            h: node.h,
            is_current: current_keys.contains(&node.id),
            is_member: member_keys.contains(&node.id),
            context_availability: if member_keys.contains(&node.id) {
                InspectorGraphContextAvailability::Available
            } else {
                InspectorGraphContextAvailability::RelationshipContextOnly
            },
            activation_revision: member_keys
                .contains(&node.id)
                .then(|| exact[&node.id].clone()),
        })
        .collect();
    let effective_supersedes = detail
        .effective_supersedes
        .iter()
        .map(|(successor, predecessor)| {
            let from = exact_revision_graph_key(successor);
            let to = exact_revision_graph_key(predecessor);
            Ok(ChangeRevisionGraphEffectiveEdge {
                path: paths
                    .get(&(from.clone(), to.clone()))
                    .cloned()
                    .ok_or_else(|| "mmdflux omitted an effective Change edge".to_owned())?,
                from,
                to,
                successor: successor.clone(),
                predecessor: predecessor.clone(),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let pending_or_conflicting_claims = detail
        .pending_or_conflicting_edges
        .iter()
        .map(|claim| {
            let from = exact_revision_graph_key(&claim.successor);
            let to = exact_revision_graph_key(&claim.predecessor);
            Ok(ChangeRevisionGraphClaimEdge {
                claim_id: claim.claim_id.as_str().to_owned(),
                path: paths
                    .get(&(from.clone(), to.clone()))
                    .cloned()
                    .ok_or_else(|| "mmdflux omitted a pending Change claim edge".to_owned())?,
                from,
                to,
                successor: claim.successor.clone(),
                predecessor: claim.predecessor.clone(),
                diagnostics: claim.diagnostics.clone(),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(Some(ChangeRevisionGraphPresentation {
        nodes: graph_nodes,
        effective_supersedes,
        pending_or_conflicting_claims,
        bounds: layout.bounds,
        diagnostics: detail.diagnostics.clone(),
    }))
}

fn fact_relationship_graph(
    detail: &ChangeRevisionDetailV1,
    relationships: &[crate::cli::change::ExactFactRelationship],
) -> Result<Option<FactRelationshipGraphPresentation>, String> {
    #[derive(Clone)]
    struct NodeInput {
        kind: &'static str,
        revision: RevisionRefV1,
        fact_id: Option<String>,
        family: Option<String>,
        is_head: bool,
        is_superseded: bool,
        activation_revision: Option<RevisionRefV1>,
    }

    let mut inputs = BTreeMap::<String, NodeInput>::new();
    for fact in &detail.fact_presentations {
        let id = exact_fact_graph_key(&fact.origin_revision, &fact.family, &fact.fact_id);
        let activation_revision = (fact.origin_revision == detail.revision
            || fact.presented_in_revision.as_ref() == Some(&detail.revision))
        .then(|| detail.revision.clone());
        inputs.insert(
            id,
            NodeInput {
                kind: "fact",
                revision: fact.origin_revision.clone(),
                fact_id: Some(fact.fact_id.clone()),
                family: Some(fact.family.clone()),
                is_head: fact.family_state == FactFamilyStateV1::Current,
                is_superseded: fact.family_state == FactFamilyStateV1::Stale,
                activation_revision,
            },
        );
    }
    for port in &detail.fact_ports {
        let (origin_family, origin_id) = fact_ref_parts(&port.origin_fact);
        inputs
            .entry(exact_fact_graph_key(
                &port.origin_revision,
                origin_family,
                origin_id,
            ))
            .or_insert_with(|| NodeInput {
                kind: "fact",
                revision: port.origin_revision.clone(),
                fact_id: Some(origin_id.to_owned()),
                family: Some(origin_family.to_owned()),
                is_head: false,
                is_superseded: false,
                activation_revision: None,
            });
        if let Some(target_fact) = &port.target_fact {
            let (family, fact_id) = fact_ref_parts(target_fact);
            inputs
                .entry(exact_fact_graph_key(&port.target_revision, family, fact_id))
                .or_insert_with(|| NodeInput {
                    kind: "fact",
                    revision: port.target_revision.clone(),
                    fact_id: Some(fact_id.to_owned()),
                    family: Some(family.to_owned()),
                    is_head: false,
                    is_superseded: false,
                    activation_revision: None,
                });
        } else {
            inputs
                .entry(exact_revision_graph_key(&port.target_revision))
                .or_insert_with(|| NodeInput {
                    kind: "revision",
                    revision: port.target_revision.clone(),
                    fact_id: None,
                    family: None,
                    is_head: false,
                    is_superseded: false,
                    activation_revision: (port.target_revision == detail.revision)
                        .then(|| detail.revision.clone()),
                });
        }
    }
    if inputs.is_empty() {
        return Ok(None);
    }
    let display_labels = inputs
        .iter()
        .map(|(id, input)| {
            let label = input.fact_id.as_deref().map_or_else(
                || {
                    format!(
                        "Revision · {}",
                        short_graph_ref(input.revision.revision_id.as_str())
                    )
                },
                |fact_id| {
                    fact_graph_node_label(
                        input.family.as_deref().expect("fact graph family"),
                        fact_id,
                    )
                },
            );
            (id.clone(), label)
        })
        .collect::<BTreeMap<_, _>>();
    let mut topology = BTreeSet::<(String, String)>::new();
    for relationship in relationships {
        topology.insert((
            exact_fact_graph_key(
                &relationship.origin_revision,
                relationship.family,
                &relationship.from_fact_id,
            ),
            exact_fact_graph_key(
                &relationship.origin_revision,
                relationship.family,
                &relationship.to_fact_id,
            ),
        ));
    }
    for port in &detail.fact_ports {
        let (origin_family, origin_id) = fact_ref_parts(&port.origin_fact);
        let from = exact_fact_graph_key(&port.origin_revision, origin_family, origin_id);
        let to = if let Some(target_fact) = &port.target_fact {
            let (family, fact_id) = fact_ref_parts(target_fact);
            exact_fact_graph_key(&port.target_revision, family, fact_id)
        } else {
            exact_revision_graph_key(&port.target_revision)
        };
        topology.insert((from, to));
    }
    let nodes = inputs
        .iter()
        .map(|(id, input)| SupersessionLayoutNode {
            id: id.clone(),
            label: display_labels[id].clone(),
            is_head: input.is_head,
            is_superseded: input.is_superseded,
        })
        .collect::<Vec<_>>();
    let layout_edges = topology
        .into_iter()
        .map(|(from, to)| SupersessionLayoutEdge {
            from,
            to,
            kind: None,
        })
        .collect::<Vec<_>>();
    let layout = layout_supersession_graph(&nodes, &layout_edges)?;
    let paths = laid_out_paths(&layout);
    let graph_nodes = layout
        .nodes
        .iter()
        .map(|node| {
            let input = &inputs[&node.id];
            FactRelationshipGraphNode {
                id: node.id.clone(),
                kind: input.kind,
                revision: input.revision.clone(),
                display_label: display_labels[&node.id].clone(),
                fact_id: input.fact_id.clone(),
                family: input.family.clone(),
                x: node.x,
                y: node.y,
                w: node.w,
                h: node.h,
                context_availability: if input.activation_revision.is_some() {
                    InspectorGraphContextAvailability::Available
                } else {
                    InspectorGraphContextAvailability::RelationshipContextOnly
                },
                activation_revision: input.activation_revision.clone(),
            }
        })
        .collect();
    let relationship_edge = |relationship: &crate::cli::change::ExactFactRelationship| {
        let from = exact_fact_graph_key(
            &relationship.origin_revision,
            relationship.family,
            &relationship.from_fact_id,
        );
        let to = exact_fact_graph_key(
            &relationship.origin_revision,
            relationship.family,
            &relationship.to_fact_id,
        );
        Ok(FactRelationshipEdge {
            path: paths
                .get(&(from.clone(), to.clone()))
                .cloned()
                .ok_or_else(|| "mmdflux omitted an exact fact edge".to_owned())?,
            from,
            to,
            origin_revision: relationship.origin_revision.clone(),
            from_fact_id: relationship.from_fact_id.clone(),
            to_fact_id: relationship.to_fact_id.clone(),
        })
    };
    let observation_supersedes = relationships
        .iter()
        .filter(|relationship| {
            relationship.kind
                == crate::cli::change::ExactFactRelationshipKind::ObservationSupersedes
        })
        .map(relationship_edge)
        .collect::<Result<Vec<_>, String>>()?;
    let assessment_replaces = relationships
        .iter()
        .filter(|relationship| {
            relationship.kind == crate::cli::change::ExactFactRelationshipKind::AssessmentReplaces
        })
        .map(relationship_edge)
        .collect::<Result<Vec<_>, String>>()?;
    let fact_ports = detail
        .fact_ports
        .iter()
        .map(|port| fact_port_relationship_edge(port, &paths))
        .collect::<Result<Vec<_>, String>>()?;
    Ok(Some(FactRelationshipGraphPresentation {
        nodes: graph_nodes,
        observation_supersedes,
        assessment_replaces,
        fact_ports,
        bounds: layout.bounds,
    }))
}

fn fact_port_relationship_edge(
    port: &FactPortPresentationV1,
    paths: &BTreeMap<(String, String), Vec<[f64; 2]>>,
) -> Result<FactPortRelationshipEdge, String> {
    let (origin_family, origin_id) = fact_ref_parts(&port.origin_fact);
    let from = exact_fact_graph_key(&port.origin_revision, origin_family, origin_id);
    let to = if let Some(target_fact) = &port.target_fact {
        let (family, fact_id) = fact_ref_parts(target_fact);
        exact_fact_graph_key(&port.target_revision, family, fact_id)
    } else {
        exact_revision_graph_key(&port.target_revision)
    };
    Ok(FactPortRelationshipEdge {
        port_id: port.port_id.clone(),
        path: paths
            .get(&(from.clone(), to.clone()))
            .cloned()
            .ok_or_else(|| "mmdflux omitted an explicit fact-port edge".to_owned())?,
        from,
        to,
        origin_revision: port.origin_revision.clone(),
        origin_fact: port.origin_fact.clone(),
        target_revision: port.target_revision.clone(),
        target_fact: port.target_fact.clone(),
        relation: port.relation,
        applicability: port.applicability,
        diagnostics: port.diagnostics.clone(),
    })
}

fn splice_inspector_presentation(
    value: &mut serde_json::Value,
    field: &str,
    presentation: impl Serialize,
) -> Result<(), String> {
    let object = value
        .as_object_mut()
        .ok_or_else(|| "Inspector document is not an object".to_owned())?;
    let inspector = object
        .entry("inspectorPresentation".to_owned())
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or_else(|| "Inspector presentation slot is not an object".to_owned())?;
    inspector.insert(
        field.to_owned(),
        serde_json::to_value(presentation).map_err(|error| error.to_string())?,
    );
    Ok(())
}

/// Inspector-private, additive fact-level supersession graphs for one revision,
/// spliced into `/api/revisions/{id}`. Fork-gated: a sub-field is present only
/// when that fact type forks, and the whole struct is omitted when neither does,
/// so a non-forked revision's wire is byte-identical. Never added to the shared
/// `pointbreak.review-revision` document.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FactSupersessionDocument {
    #[serde(skip_serializing_if = "Option::is_none")]
    assessments: Option<FactGraphDocument>,
    #[serde(skip_serializing_if = "Option::is_none")]
    observations: Option<FactGraphDocument>,
}

impl FactSupersessionDocument {
    fn is_empty(&self) -> bool {
        self.assessments.is_none() && self.observations.is_none()
    }
}

/// One fact type's laid-out supersession graph. `laidOut` is the exact revision
/// `ThreadLayout` wire; its edges additionally carry `kind`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FactGraphDocument {
    laid_out: ThreadLayout,
}

/// One `/api/revisions` entry: the shared `RevisionListEntry` re-keyed into the
/// inspector's snapshot vocabulary (`snapshotId`, `snapshotContentHash`), plus
/// the additive, path-private `targetDisplay`, revision-scoped `diagnostics`, and
/// server-computed `overview`. The shared `pointbreak.review-revision-list`
/// document is untouched; this is the inspector-private wire shape. Fields are
/// listed explicitly so a new shared field forces a naming decision on this
/// surface. The optional Git provenance triple is the deliberate exception:
/// flattening that one typed invariant preserves the established Git-backed
/// fields while omitting the complete triple for a non-Git revision.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RevisionEntryDocument {
    captured_at: String,
    revision_id: RevisionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    snapshot_id: ObjectId,
    #[serde(flatten)]
    git_provenance: Option<GitProvenance>,
    snapshot_content_hash: String,
    commit_range: RevisionCommitRangeView,
    merge_status: String,
    grouped_revision_ids: Vec<RevisionId>,
    target_display: TargetDisplay,
    diagnostics: Vec<ProjectionDiagnostic>,
    overview: RevisionOverviewDocument,
}

struct RevisionEntryOverviewDocument {
    overview: RevisionOverviewDocument,
    diagnostics: Vec<ProjectionDiagnostic>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RevisionOverviewDocument {
    current_assessment: RevisionOverviewAssessmentDocument,
    attention: RevisionAttentionDocument,
    validation_continuity: ValidationContinuitySummary,
    counts: RevisionOverviewCounts,
    latest_activity: Option<RevisionLatestActivityDocument>,
    /// The per-revision fact-meta aggregation the client's revision search
    /// index folds: track ids, writer actor ids, and observation tags unioned
    /// across the four fact families. Additive, always present.
    tracks: Vec<String>,
    actors: Vec<String>,
    tags: Vec<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RevisionOverviewAssessmentDocument {
    status: &'static str,
    assessment: Option<ReviewAssessment>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RevisionAttentionDocument {
    unassessed: bool,
    accepted_with_follow_up: bool,
    open_input_request_count: usize,
    /// Requests with a resolved response only — the client's `is:answered`
    /// source. Ambiguous (multi-response) requests count in neither this nor
    /// the open count. Additive, always present.
    responded_input_request_count: usize,
    failed_validation_count: usize,
    errored_validation_count: usize,
    stale_fact_count: usize,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RevisionOverviewCounts {
    files: usize,
    rows: usize,
    observations: usize,
    input_requests: usize,
    assessments: usize,
    validation_checks: usize,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RevisionLatestActivityDocument {
    kind: &'static str,
    title: String,
    at: String,
}

/// The literal floor label shown when no worktree basename can be derived.
const WORKING_TREE_FLOOR: &str = "working tree";
/// The floor label for a commit target whose OID is empty/unreadable. Distinct
/// from the worktree floor: a commit target is never a "working tree".
const GIT_COMMIT_FLOOR: &str = "git commit";
/// Honest display floor for a revision that has no capture-time Git coordinates.
const NON_GIT_REVISION_FLOOR: &str = "non-git revision";
/// Length of the git-style short commit OID used for head labels (git's default).
const SHORT_OID_LEN: usize = 7;
/// Maximum number of Unicode scalar values in the display-only work label,
/// including the visible ellipsis when truncation is required.
const WORK_LABEL_MAX_CHARS: usize = 120;

/// Path-private display view-model for a Revision target.
///
/// Derived at read time from fields already present in a captured unit. The raw
/// worktree path never enters this block: only the final path component (a
/// basename) and a short commit OID are exposed, so the inspector can show a
/// meaningful worktree/head label without leaking absolute paths into its JSON.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TargetDisplay {
    /// `"working_tree"` for a Git working-tree target; `"git_commit"` for a
    /// commit target (e.g. a commit-range capture); `"non_git"` when capture-time
    /// Git coordinates are absent.
    kind: &'static str,
    /// For a working-tree target, the worktree-root basename (or the
    /// `"working tree"` floor). For a commit target, the short target OID (or
    /// the `"git commit"` floor). For a non-Git revision, `"non-git revision"`.
    label: String,
    /// Display-only semantic description of the captured work. Immutable ids
    /// remain the authority; this value is never used for addressing.
    work_label: WorkLabel,
    #[serde(skip_serializing_if = "Option::is_none")]
    head: Option<HeadDisplay>,
    /// Always true: this block is built from path-free fields and never carries
    /// the raw worktree path.
    path_private: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkLabel {
    text: String,
    source: WorkLabelSource,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum WorkLabelSource {
    CommitSubject,
    CurrentRef,
    SourceFallback,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HeadDisplay {
    commit_oid_short: String,
    /// Capture-time head label. The baseline label is the short commit OID; a
    /// branch label is a deferred follow-up.
    label: String,
    /// Reserved for a deferred live-branch probe; rendered as current/live,
    /// never as capture-time provenance.
    #[serde(skip_serializing_if = "Option::is_none")]
    live_branch: Option<String>,
}

/// Derive the path-private [`TargetDisplay`] for a captured unit from its target
/// and base endpoints.
///
/// Pure: reads only captured fields, never the filesystem, and never rewrites
/// identity.
fn derive_target_display(
    target: &ReviewEndpoint,
    base: &ReviewEndpoint,
    work_label: WorkLabel,
) -> TargetDisplay {
    let (kind, label) = match target {
        ReviewEndpoint::GitWorkingTree { worktree_root } => {
            ("working_tree", basename_label(worktree_root))
        }
        ReviewEndpoint::GitCommit { commit_oid, .. } => (
            "git_commit",
            short_oid(commit_oid).unwrap_or_else(|| GIT_COMMIT_FLOOR.to_owned()),
        ),
        ReviewEndpoint::GitTree { tree_oid } => (
            "git_tree",
            short_oid(tree_oid).unwrap_or_else(|| "tree".to_owned()),
        ),
        ReviewEndpoint::GitIndex { tree_oid } => (
            "git_index",
            short_oid(tree_oid).unwrap_or_else(|| "index".to_owned()),
        ),
    };
    TargetDisplay {
        kind,
        label,
        work_label,
        head: head_display(base),
        // The raw worktree path is never copied into this block.
        path_private: true,
    }
}

fn non_git_target_display() -> TargetDisplay {
    TargetDisplay {
        kind: "non_git",
        label: NON_GIT_REVISION_FLOOR.to_owned(),
        work_label: WorkLabel {
            text: NON_GIT_REVISION_FLOOR.to_owned(),
            source: WorkLabelSource::SourceFallback,
        },
        head: None,
        path_private: true,
    }
}

fn revision_target_display(
    provenance: Option<&GitProvenance>,
    commit_range: &RevisionCommitRangeView,
    commit_subjects: &BTreeMap<String, String>,
) -> TargetDisplay {
    let Some(provenance) = provenance else {
        return non_git_target_display();
    };
    let work_label = derive_work_label(
        &provenance.source,
        &provenance.base,
        &provenance.target,
        commit_range,
        commit_subjects,
    );
    derive_target_display(&provenance.target, &provenance.base, work_label)
}

fn derive_work_label(
    source: &RevisionSource,
    base: &ReviewEndpoint,
    target: &ReviewEndpoint,
    commit_range: &RevisionCommitRangeView,
    commit_subjects: &BTreeMap<String, String>,
) -> WorkLabel {
    let label = match source {
        RevisionSource::GitCommitRange { .. } => commit_subject_label(target, commit_subjects)
            .unwrap_or_else(|| WorkLabel {
                text: format!(
                    "commit range {}..{}",
                    endpoint_short_oid(base),
                    endpoint_short_oid(target)
                ),
                source: WorkLabelSource::SourceFallback,
            }),
        RevisionSource::GitRootCommit { .. } => commit_subject_label(target, commit_subjects)
            .unwrap_or_else(|| WorkLabel {
                text: format!("root commit {}", endpoint_short_oid(target)),
                source: WorkLabelSource::SourceFallback,
            }),
        RevisionSource::GitStaged { .. } => {
            source_or_ref_label("staged changes", "staged changes on", commit_range)
        }
        RevisionSource::GitUnstaged { .. } => {
            source_or_ref_label("unstaged changes", "unstaged changes on", commit_range)
        }
        RevisionSource::GitWorktree { .. } => source_or_ref_label(
            "working-tree changes",
            "working-tree changes on",
            commit_range,
        ),
    };
    WorkLabel {
        text: clamp_work_label(&label.text),
        source: label.source,
    }
}

fn commit_subject_label(
    target: &ReviewEndpoint,
    commit_subjects: &BTreeMap<String, String>,
) -> Option<WorkLabel> {
    let ReviewEndpoint::GitCommit { commit_oid, .. } = target else {
        return None;
    };
    commit_subjects.get(commit_oid).map(|subject| WorkLabel {
        text: subject.clone(),
        source: WorkLabelSource::CommitSubject,
    })
}

fn source_or_ref_label(
    fallback: &str,
    with_ref: &str,
    commit_range: &RevisionCommitRangeView,
) -> WorkLabel {
    match sole_current_ref(commit_range) {
        Some(reference) => WorkLabel {
            text: format!("{with_ref} {}", short_ref(reference)),
            source: WorkLabelSource::CurrentRef,
        },
        None => WorkLabel {
            text: fallback.to_owned(),
            source: WorkLabelSource::SourceFallback,
        },
    }
}

fn sole_current_ref(commit_range: &RevisionCommitRangeView) -> Option<&str> {
    let refs = commit_range
        .current_refs
        .iter()
        .map(|association| association.ref_name.as_str())
        .collect::<BTreeSet<_>>();
    (refs.len() == 1).then(|| *refs.first().expect("one ref is present"))
}

fn short_ref(reference: &str) -> &str {
    reference
        .strip_prefix("refs/heads/")
        .or_else(|| reference.strip_prefix("refs/remotes/"))
        .unwrap_or(reference)
}

fn endpoint_short_oid(endpoint: &ReviewEndpoint) -> String {
    let oid = match endpoint {
        ReviewEndpoint::GitCommit { commit_oid, .. } => commit_oid,
        ReviewEndpoint::GitTree { tree_oid } | ReviewEndpoint::GitIndex { tree_oid } => tree_oid,
        ReviewEndpoint::GitWorkingTree { .. } => return "unknown".to_owned(),
    };
    short_oid(oid).unwrap_or_else(|| "unknown".to_owned())
}

fn clamp_work_label(label: &str) -> String {
    if label.chars().count() <= WORK_LABEL_MAX_CHARS {
        return label.to_owned();
    }
    let mut clamped = label
        .chars()
        .take(WORK_LABEL_MAX_CHARS - 1)
        .collect::<String>();
    clamped.push('…');
    clamped
}

fn commit_subject_oids(source: &RevisionSource, target: &ReviewEndpoint) -> Option<String> {
    if !matches!(
        source,
        RevisionSource::GitCommitRange { .. } | RevisionSource::GitRootCommit { .. }
    ) {
        return None;
    }
    match target {
        ReviewEndpoint::GitCommit { commit_oid, .. } if !commit_oid.is_empty() => {
            Some(commit_oid.clone())
        }
        _ => None,
    }
}

/// Final non-empty path component of a worktree root, or the `"working tree"`
/// floor when the path is empty, the filesystem root, or not representable.
fn basename_label(worktree_root: &str) -> String {
    Path::new(worktree_root)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| WORKING_TREE_FLOOR.to_owned())
}

/// Git-style short commit OID: the first [`SHORT_OID_LEN`] characters, or the
/// whole oid when shorter. Returns `None` for an empty oid.
fn short_oid(commit_oid: &str) -> Option<String> {
    if commit_oid.is_empty() {
        return None;
    }
    Some(commit_oid.chars().take(SHORT_OID_LEN).collect())
}

/// Head label for a base endpoint: a short OID for a Git commit, else `None`.
fn head_display(base: &ReviewEndpoint) -> Option<HeadDisplay> {
    match base {
        ReviewEndpoint::GitCommit { commit_oid, .. } => {
            let short = short_oid(commit_oid)?;
            Some(HeadDisplay {
                label: short.clone(),
                commit_oid_short: short,
                live_branch: None,
            })
        }
        ReviewEndpoint::GitTree { .. }
        | ReviewEndpoint::GitIndex { .. }
        | ReviewEndpoint::GitWorkingTree { .. } => None,
    }
}

/// Insert a derived `targetDisplay` into the `revision` object of a serialized
/// `/api/revision` document, leaving every existing field (including the verbatim
/// `target`) in place. A no-op if `revision` is not an object.
fn splice_target_display(
    document: &mut serde_json::Value,
    target_display: TargetDisplay,
) -> Result<(), String> {
    let value = serde_json::to_value(target_display).map_err(|error| error.to_string())?;
    if let Some(revision) = document
        .get_mut("revision")
        .and_then(|ru| ru.as_object_mut())
    {
        revision.insert("targetDisplay".to_owned(), value);
    }
    Ok(())
}

/// Re-key each shared list entry into the inspector's snapshot vocabulary and
/// attach the derived, additive display fields.
fn to_unit_entry_documents(
    entries: Vec<RevisionListEntry>,
    mut overviews: BTreeMap<String, RevisionEntryOverviewDocument>,
    commit_subjects: &BTreeMap<String, String>,
) -> Result<Vec<RevisionEntryDocument>, String> {
    entries
        .into_iter()
        .map(|entry| {
            // Exhaustive destructure: a new shared field fails compilation here
            // and forces a deliberate naming decision on the inspector wire.
            let RevisionListEntry {
                captured_at,
                revision_id,
                summary,
                object_id,
                git_provenance,
                object_artifact_content_hash,
                commit_range,
                merge_status,
                grouped_revision_ids,
                // Classification-only input (already folded into mergeStatus);
                // deliberately not a wire field.
                merge_status_view: _,
            } = entry;
            let target_display =
                revision_target_display(git_provenance.as_ref(), &commit_range, commit_subjects);
            let overview = overviews.remove(revision_id.as_str()).ok_or_else(|| {
                format!("missing overview for revision: {}", revision_id.as_str())
            })?;
            Ok(RevisionEntryDocument {
                captured_at,
                revision_id,
                summary,
                snapshot_id: object_id,
                git_provenance,
                snapshot_content_hash: object_artifact_content_hash,
                commit_range,
                merge_status,
                grouped_revision_ids,
                target_display,
                diagnostics: overview.diagnostics,
                overview: overview.overview,
            })
        })
        .collect()
}

/// Default-off overview seam for one `/api/revisions` page. One exhaustive
/// authoritative pass builds the requested revisions' overviews, replacing the
/// per-revision N+1 (`show_revision` once per entry). Snapshot-read failures add
/// a diagnostic only to their revision. The active route bypasses this helper and
/// hydrates only the requested revisions from the derived generation.
fn revision_overviews(
    repo: &Path,
    entries: &[RevisionListEntry],
    trust_set: &TrustSet,
    snapshot_summaries: &Arc<SnapshotSummaryCache>,
) -> Result<BTreeMap<String, RevisionEntryOverviewDocument>, String> {
    let span = tracing::debug_span!(
        "shore.inspect.revisions.revision_overviews",
        revision_count = entries.len()
    );
    let _guard = span.enter();

    // Build overviews for exactly the listed entries (explicit filters and grouping
    // may remove captures). The overview slice reads no member readbacks or
    // principal diagnostics, so the verification-policy / actor-attributes /
    // delegation-map inputs are dropped; the trust set is retained — it drives the
    // operative-removal decision behind file_count/row_count. The caller discovers
    // it once so this page build uses one coherent reader configuration.
    let overviews = {
        let span = tracing::debug_span!("shore.inspect.revisions.show_revision_overviews");
        let _guard = span.enter();
        show_revision_overviews(
            RevisionOverviewsOptions::new(repo)
                .with_revisions(entries.iter().map(|entry| entry.revision_id.clone()))
                .with_read_for_display(true)
                .with_trust_set(trust_set.clone())
                .with_snapshot_summary_cache(Arc::clone(snapshot_summaries)),
        )
        .map_err(|error| {
            tracing::debug!(error = %error, "inspect_unit_overviews_failed");
            format!("revision overviews not available: {error}")
        })?
    };

    let documents = {
        let span = tracing::debug_span!("shore.inspect.revisions.overview_documents");
        let _guard = span.enter();
        let mut documents = BTreeMap::new();
        for entry in entries {
            let revision_id = entry.revision_id.as_str().to_owned();
            let overview = overviews
                .get(&entry.revision_id)
                .ok_or_else(|| format!("revision overview not available: {revision_id}"))?;
            documents.insert(
                revision_id,
                RevisionEntryOverviewDocument {
                    overview: revision_overview_document(overview, &entry.captured_at),
                    diagnostics: overview.diagnostics.clone(),
                },
            );
        }
        documents
    };

    Ok(documents)
}

fn revision_overview_document(
    result: &RevisionOverview,
    captured_at: &str,
) -> RevisionOverviewDocument {
    let summary = &result.summary;
    let mut tracks: BTreeSet<String> = BTreeSet::new();
    let mut actors: BTreeSet<String> = BTreeSet::new();
    let mut tags: BTreeSet<String> = BTreeSet::new();
    for observation in &result.observations {
        tracks.insert(observation.track_id.as_str().to_owned());
        actors.insert(observation.writer.actor_id.as_str().to_owned());
        tags.extend(observation.tags.iter().cloned());
    }
    for request in &result.input_requests {
        tracks.insert(request.track_id.as_str().to_owned());
        actors.insert(request.writer.actor_id.as_str().to_owned());
    }
    for assessment in &result.assessments {
        tracks.insert(assessment.track_id.as_str().to_owned());
        actors.insert(assessment.writer.actor_id.as_str().to_owned());
    }
    for check in &result.validation_checks {
        tracks.insert(check.track_id.as_str().to_owned());
        actors.insert(check.writer.actor_id.as_str().to_owned());
    }
    let validation_continuity = classify_validation_continuity(&result.validation_checks);
    RevisionOverviewDocument {
        current_assessment: overview_current_assessment(&result.current_assessment.status),
        attention: RevisionAttentionDocument {
            unassessed: result.current_assessment.status == CurrentAssessmentStatus::Unassessed,
            accepted_with_follow_up: current_assessment_includes_follow_up(
                &result.current_assessment.status,
            ),
            open_input_request_count: result
                .input_requests
                .iter()
                .filter(|request| request.status == InputRequestStatus::Open)
                .count(),
            responded_input_request_count: result
                .input_requests
                .iter()
                .filter(|request| request.status == InputRequestStatus::Responded)
                .count(),
            failed_validation_count: validation_continuity.summary.outstanding_failed_count,
            errored_validation_count: validation_continuity.summary.outstanding_errored_count,
            stale_fact_count: stale_review_fact_count(&result.superseded_by, summary),
        },
        validation_continuity: validation_continuity.summary,
        counts: RevisionOverviewCounts {
            files: summary.file_count,
            rows: summary.row_count,
            observations: summary.observation_count,
            input_requests: summary.input_request_count,
            assessments: summary.assessment_count,
            validation_checks: summary.validation_check_count,
        },
        latest_activity: latest_revision_activity(result, captured_at),
        tracks: tracks.into_iter().collect(),
        actors: actors.into_iter().collect(),
        tags: tags.into_iter().collect(),
    }
}

fn overview_current_assessment(
    status: &CurrentAssessmentStatus,
) -> RevisionOverviewAssessmentDocument {
    RevisionOverviewAssessmentDocument {
        status: status.as_str(),
        assessment: match status {
            CurrentAssessmentStatus::Resolved(assessment) => Some(*assessment),
            CurrentAssessmentStatus::Unassessed | CurrentAssessmentStatus::Ambiguous(_) => None,
        },
    }
}

fn latest_revision_activity(
    result: &RevisionOverview,
    captured_at: &str,
) -> Option<RevisionLatestActivityDocument> {
    let mut latest = Some(RevisionLatestActivityDocument {
        kind: "revision",
        title: "Revision captured".to_owned(),
        at: captured_at.to_owned(),
    });

    for observation in &result.observations {
        set_latest_activity(
            &mut latest,
            "observation",
            observation.title.clone(),
            observation.created_at.clone(),
        );
    }
    for request in &result.input_requests {
        set_latest_activity(
            &mut latest,
            "input_request",
            request.title.clone(),
            request.created_at.clone(),
        );
        for response in &request.responses {
            set_latest_activity(
                &mut latest,
                "input_request",
                "Input request response".to_owned(),
                response.created_at.clone(),
            );
        }
    }
    for assessment in &result.assessments {
        let title = assessment
            .summary
            .clone()
            .unwrap_or_else(|| format!("Assessment: {}", assessment_label(assessment.assessment)));
        set_latest_activity(
            &mut latest,
            "assessment",
            title,
            assessment.created_at.clone(),
        );
    }
    for check in &result.validation_checks {
        let at = check
            .completed_at
            .clone()
            .unwrap_or_else(|| check.created_at.clone());
        set_latest_activity(&mut latest, "validation", check.check_name.clone(), at);
    }
    latest
}

fn set_latest_activity(
    latest: &mut Option<RevisionLatestActivityDocument>,
    kind: &'static str,
    title: String,
    at: String,
) {
    let is_later = latest
        .as_ref()
        .is_none_or(|current| compare_event_instants(&at, &current.at).is_gt());
    if is_later {
        *latest = Some(RevisionLatestActivityDocument { kind, title, at });
    }
}

fn assessment_label(assessment: ReviewAssessment) -> &'static str {
    match assessment {
        ReviewAssessment::Accepted => "accepted",
        ReviewAssessment::AcceptedWithFollowUp => "accepted with follow-up",
        ReviewAssessment::NeedsChanges => "needs changes",
        ReviewAssessment::NeedsClarification => "needs clarification",
    }
}

/// The advisory verification + reader enrichment config for the base projection.
/// The library cannot reach these `pub(crate)` `discover_*` helpers (INV-8), so
/// the binary builds the config here and passes it in — the single call site
/// (reused by the projection cache in a later phase).
fn inspect_base_config(repo: &Path) -> BaseProjectionConfig {
    BaseProjectionConfig {
        verification_policy: Some(EventVerificationPolicy::advisory()),
        trust_set: crate::cli::common::discover_trust_set(repo),
        actor_attributes: crate::cli::common::discover_actor_attributes(repo),
        delegation_map: crate::cli::common::discover_delegation_map(repo),
        removal_policy: pointbreak::session::RemovalPolicy::default(),
    }
}

/// The server-side query surface for `/api/history`: reuse the cached
/// body-hydrated base projection (rebuilt only when the store's head marker
/// moves — #255 / INV-5), then run the pure `apply_history_query` (filter →
/// facets → order → window). `query`/`page` carry the parsed params; the
/// `at` › `offset` precedence lives inside `apply_history_query`.
pub(super) fn history_json(
    repo: &Path,
    cache: &super::cache::HistoryProjectionCache,
    query: &HistoryQuery,
    page: &HistoryPage,
) -> Result<String, String> {
    let span = tracing::debug_span!("shore.inspect.api.history_json");
    let _guard = span.enter();

    if let Some(limit) = default_history_page_limit(query, page) {
        let span = tracing::debug_span!("shore.inspect.history.default_page_fast_path");
        let _guard = span.enter();
        let key = history_cache_key(repo)?;
        if let Some(base) = cache.try_get(&key) {
            let span = tracing::debug_span!("shore.inspect.history.default_page_cache_hit");
            let _guard = span.enter();
            let out = apply_history_query(&base, query, page);
            return serialize_history_payload(out);
        }
        let out = default_history_page_projection(repo, &key.config, limit, query.order)
            .map_err(|error| error.to_string())?;
        return serialize_history_payload(out);
    }

    let base = cached_history_base(repo, cache)?;
    let out = apply_history_query(&base, query, page);
    serialize_history_payload(out)
}

/// Build one explicit authoritative history response without consulting or
/// populating the server's retained whole-history cache. The default page keeps
/// the existing slice-before-hydrate fast path; non-default queries may remain
/// history-proportional, but their decoded base dies with this request.
pub(super) fn authoritative_history_json(
    repo: &Path,
    query: &HistoryQuery,
    page: &HistoryPage,
) -> Result<String, String> {
    let config = inspect_base_config(repo);
    let out = if let Some(limit) = default_history_page_limit(query, page) {
        default_history_page_projection(repo, &config, limit, query.order)
            .map_err(|error| error.to_string())?
    } else {
        let base = history_base_projection(repo, &config).map_err(|error| error.to_string())?;
        apply_history_query(&base, query, page)
    };
    serialize_history_payload(out)
}

pub(super) fn routed_history_json(
    repo: &Path,
    derived: &DerivedHistoryAccess,
    cache: &super::cache::HistoryProjectionCache,
    query: &HistoryQuery,
    page: &HistoryPage,
) -> Result<RoutedJson, String> {
    match derived.history(query, page, &inspect_base_config(repo))? {
        DerivedHistoryRoute::Off | DerivedHistoryRoute::ExhaustiveSearchFallback => {
            history_json(repo, cache, query, page).map(RoutedJson::Ok)
        }
        DerivedHistoryRoute::Ready(page) => {
            serialize_derived_history_payload(page).map(RoutedJson::Ok)
        }
        DerivedHistoryRoute::Unavailable(status) => Ok(RoutedJson::Unavailable(status)),
    }
}

/// Count filtered history entries newer than a cursor over the same cached,
/// body-hydrated base used by `/api/history`, without serializing any entries.
pub(super) fn new_count_json(
    repo: &Path,
    cache: &super::cache::HistoryProjectionCache,
    query: &HistoryQuery,
    since_occurred_at: &str,
    since_event_id: &str,
) -> Result<String, String> {
    let base = cached_history_base(repo, cache)?;
    let since = HistoryCursor {
        occurred_at: since_occurred_at.to_owned(),
        event_id: EventId::new(since_event_id),
    };
    serialize_new_count(count_new_since(&base, query, &since))
}

pub(super) fn authoritative_new_count_json(
    repo: &Path,
    query: &HistoryQuery,
    since_occurred_at: &str,
    since_event_id: &str,
) -> Result<String, String> {
    let base = history_base_projection(repo, &inspect_base_config(repo))
        .map_err(|error| error.to_string())?;
    let since = HistoryCursor {
        occurred_at: since_occurred_at.to_owned(),
        event_id: EventId::new(since_event_id),
    };
    serialize_new_count(count_new_since(&base, query, &since))
}

pub(super) fn routed_new_count_json(
    repo: &Path,
    derived: &DerivedHistoryAccess,
    cache: &super::cache::HistoryProjectionCache,
    query: &HistoryQuery,
    since_occurred_at: &str,
    since_event_id: &str,
) -> Result<RoutedJson, String> {
    let since = HistoryCursor {
        occurred_at: since_occurred_at.to_owned(),
        event_id: EventId::new(since_event_id),
    };
    match derived.new_count(query, &since)? {
        DerivedHistoryRoute::Off | DerivedHistoryRoute::ExhaustiveSearchFallback => {
            new_count_json(repo, cache, query, since_occurred_at, since_event_id)
                .map(RoutedJson::Ok)
        }
        DerivedHistoryRoute::Ready(result) => {
            serialize_derived_new_count(result).map(RoutedJson::Ok)
        }
        DerivedHistoryRoute::Unavailable(status) => Ok(RoutedJson::Unavailable(status)),
    }
}

pub(super) fn routed_zero_new_count_json(
    derived: &DerivedHistoryAccess,
) -> Result<RoutedJson, String> {
    match derived.freshness()? {
        DerivedHistoryRoute::Off | DerivedHistoryRoute::Unavailable(_) => {
            zero_new_count_json().map(RoutedJson::Ok)
        }
        DerivedHistoryRoute::Ready(freshness) => {
            serialize_derived_new_count(DerivedHistoryNewCount {
                projection_stamp: freshness.projection_stamp,
                new_count: 0,
            })
            .map(RoutedJson::Ok)
        }
        DerivedHistoryRoute::ExhaustiveSearchFallback => {
            Err("freshness cannot request exhaustive search".to_owned())
        }
    }
}

pub(super) fn zero_new_count_json() -> Result<String, String> {
    serialize_new_count(0)
}

fn serialize_new_count(new_count: usize) -> Result<String, String> {
    serde_json::to_string(&HistoryNewCountPayload {
        schema: "pointbreak.inspect-history-new-count",
        projection_stamp: None,
        new_count,
    })
    .map_err(|error| error.to_string())
}

fn serialize_derived_new_count(result: DerivedHistoryNewCount) -> Result<String, String> {
    serde_json::to_string(&HistoryNewCountPayload {
        schema: "pointbreak.inspect-history-new-count",
        projection_stamp: Some(result.projection_stamp),
        new_count: result.new_count,
    })
    .map_err(|error| error.to_string())
}

fn serialize_history_payload(out: pointbreak::session::QueriedHistory) -> Result<String, String> {
    let payload = HistoryPayload {
        schema: "pointbreak.inspect-history",
        event_set_hash: Some(out.event_set_hash),
        projection_stamp: None,
        event_count: out.event_count,
        history_count: out.entries.len(),
        entries: out.entries,
        facets: out.facets,
        match_count: out.match_count,
        offset: out.offset,
        match_index: out.match_index,
        diagnostics: out.diagnostics,
        query_notices: out.query_notices,
        distinct_values: out.distinct_values,
    };
    let span = tracing::debug_span!("shore.inspect.history.serialize_json");
    let _guard = span.enter();
    serde_json::to_string(&payload).map_err(|error| error.to_string())
}

fn serialize_derived_history_payload(out: DerivedHistoryPage) -> Result<String, String> {
    let payload = HistoryPayload {
        schema: "pointbreak.inspect-history",
        event_set_hash: None,
        projection_stamp: Some(out.projection_stamp),
        event_count: out.event_count,
        history_count: out.entries.len(),
        entries: out.entries,
        facets: out.facets,
        match_count: out.match_count,
        offset: out.offset,
        match_index: out.match_index,
        diagnostics: out.diagnostics,
        query_notices: out.query_notices,
        distinct_values: out.distinct_values,
    };
    serde_json::to_string(&payload).map_err(|error| error.to_string())
}

fn default_history_page_limit(query: &HistoryQuery, page: &HistoryPage) -> Option<usize> {
    (query.q.is_empty()
        && query.track.is_none()
        && query.snapshot.is_none()
        && query.types.is_none()
        && page.offset.is_none()
        && page.at.is_none())
    .then_some(page.limit?)
}

/// Exercise the history base cache without serializing a page.
///
/// Product startup no longer warms this strict path; cache-specific tests retain
/// the helper to prove the normal endpoint cache behavior directly.
#[cfg(test)]
pub(super) fn warm_history_cache(
    repo: &Path,
    cache: &super::cache::HistoryProjectionCache,
) -> Result<(), String> {
    let span = tracing::debug_span!("shore.inspect.warm_history_cache");
    let _guard = span.enter();

    cached_history_base(repo, cache).map(|_| ())
}

/// Discover the read-side configuration ONCE and carry it inside the cache
/// key, so the key and the build can never disagree on the configuration they
/// describe (#460) — the build reads `key.config` back out. The change
/// detector is the cheap monotonic head marker (no event-byte decode — plan
/// 0090) plus the whole discovered configuration the base projection renders
/// with; configuration discovery is infallible (absent/malformed documents
/// fall back to defaults) and spawns no git process after the worktree root is
/// memoized.
fn history_cache_key(repo: &Path) -> Result<super::cache::HistoryCacheKey, String> {
    let config = {
        let span = tracing::debug_span!("shore.inspect.history.inspect_base_config");
        let _guard = span.enter();
        inspect_base_config(repo)
    };
    let marker = {
        let span = tracing::debug_span!("shore.inspect.history.event_log_head_marker");
        let _guard = span.enter();
        event_log_head_marker(repo).map_err(|error| error.to_string())?
    };
    Ok(super::cache::HistoryCacheKey { marker, config })
}

fn cached_history_base(
    repo: &Path,
    cache: &super::cache::HistoryProjectionCache,
) -> Result<Arc<BaseHistoryProjection>, String> {
    let span = tracing::debug_span!("shore.inspect.history.cached_base");
    let _guard = span.enter();

    // The cached base's `eventSetHash` is the served stamp. Build-once/
    // serve-many across all queries for one store version + reader
    // configuration (#460).
    let key = history_cache_key(repo)?;
    let span = tracing::debug_span!(
        "shore.inspect.history.cache_get_or_build",
        marker = key.marker
    );
    let _guard = span.enter();
    let base = cache.get_or_build(key, |key| {
        let span = tracing::debug_span!("shore.inspect.history.cache_build");
        let _guard = span.enter();
        history_base_projection(repo, &key.config).map_err(|error| error.to_string())
    })?;
    #[cfg(feature = "longitudinal-counting")]
    base.record_longitudinal_ownership();
    Ok(base)
}

/// Test-only shorthand for the first authoritative revision page.
#[cfg(test)]
pub(super) fn revisions_json(
    repo: &Path,
    snapshot_summaries: &Arc<SnapshotSummaryCache>,
) -> Result<String, String> {
    let request = RevisionPageRequest::new(None, None)
        .map_err(|_| "invalid revision page request".to_owned())?;
    build_revisions_page_json(repo, snapshot_summaries, &request).and_then(|result| match result {
        RoutedJson::Ok(body) => Ok(body),
        RoutedJson::RestartRequired => Err("revision page restart required".to_owned()),
        RoutedJson::Unavailable(_) => unreachable!("authoritative page is always available"),
    })
}

/// Build the default-off revisions document with request-local ownership. The
/// temporary summary cache may deduplicate content reads inside this one build,
/// but is dropped with the response and never populates the server's retained
/// revisions or snapshot-summary caches.
pub(super) fn authoritative_revisions_json(
    repo: &Path,
    request: &RevisionPageRequest,
) -> Result<RoutedJson, String> {
    let snapshot_summaries = Arc::new(SnapshotSummaryCache::new());
    build_revisions_page_json(repo, &snapshot_summaries, request)
}

pub(super) fn routed_revisions_json(
    repo: &Path,
    derived: &DerivedHistoryAccess,
    snapshot_summaries: &Arc<SnapshotSummaryCache>,
    request: &RevisionPageRequest,
) -> Result<RoutedJson, String> {
    if !derived.is_active() {
        return build_revisions_page_json(repo, snapshot_summaries, request);
    }
    let trust_set = crate::cli::common::discover_trust_set(repo);
    match derived.revisions_page(repo, trust_set, Arc::clone(snapshot_summaries), request)? {
        DerivedRevisionPageRoute::Off => {
            build_revisions_page_json(repo, snapshot_summaries, request)
        }
        DerivedRevisionPageRoute::Ready(page) => {
            serialize_derived_revisions_page(repo, page).map(RoutedJson::Ok)
        }
        DerivedRevisionPageRoute::Unavailable(status) => Ok(RoutedJson::Unavailable(status)),
        DerivedRevisionPageRoute::RestartRequired => Ok(RoutedJson::RestartRequired),
    }
}

/// Derive the commit-graph stamp for one request, degrading to `None` on any
/// git failure. The freshness route uses it to expose ref-only changes without
/// making revision collection paging depend on a retained whole response.
pub(super) fn freshness_commit_graph_stamp(repo: &Path) -> Option<String> {
    let span = tracing::debug_span!("shore.inspect.commit_graph_stamp");
    let _guard = span.enter();
    commit_graph_stamp(repo).ok()
}

fn build_revisions_page_json(
    repo: &Path,
    snapshot_summaries: &Arc<SnapshotSummaryCache>,
    request: &RevisionPageRequest,
) -> Result<RoutedJson, String> {
    let span = tracing::debug_span!("shore.inspect.api.revisions_json");
    let _guard = span.enter();

    let mut result = {
        let span = tracing::debug_span!("shore.inspect.revisions.list_revisions");
        let _guard = span.enter();
        list_revisions(
            RevisionListOptions::new(repo)
                .with_read_for_display(true)
                .with_group_shared_commits(false),
        )
        .map_err(|error| error.to_string())?
    };
    let normalized_instants = result
        .entries
        .iter()
        .map(|entry| {
            parse_event_instant(&entry.captured_at)
                .map(|instant| (entry.revision_id.clone(), instant))
                .ok_or_else(|| {
                    format!(
                        "captured revision {} has an invalid instant",
                        entry.revision_id.as_str()
                    )
                })
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    result.entries.sort_by(|left, right| {
        normalized_instants[&right.revision_id]
            .cmp(&normalized_instants[&left.revision_id])
            .then_with(|| right.revision_id.as_str().cmp(left.revision_id.as_str()))
    });
    let snapshot = result.event_set_hash.clone();
    let cursor = match request.cursor(AUTHORITATIVE_REVISION_PAGE_PROFILE, &snapshot) {
        Ok(cursor) => cursor,
        Err(RevisionPageRequestError::RestartRequired) => {
            return Ok(RoutedJson::RestartRequired);
        }
        Err(RevisionPageRequestError::InvalidRequest) => {
            return Err("invalid revision page token".to_owned());
        }
    };
    let start = cursor.as_ref().map_or(0, |cursor| {
        result.entries.partition_point(|entry| {
            let captured_at_millis = normalized_instants[&entry.revision_id];
            captured_at_millis > cursor.captured_at_millis
                || (captured_at_millis == cursor.captured_at_millis
                    && entry.revision_id.as_str() >= cursor.revision_id.as_str())
        })
    });
    let total = result.revision_count;
    let mut entries = result.entries.split_off(start.min(result.entries.len()));
    let has_more = entries.len() > request.limit();
    entries.truncate(request.limit());
    let next = if has_more {
        let entry = entries.last().expect("nonempty truncated revision page");
        let captured_at_millis = parse_event_instant(&entry.captured_at)
            .ok_or_else(|| "captured revision has an invalid instant".to_owned())?;
        Some(request.next(
            AUTHORITATIVE_REVISION_PAGE_PROFILE,
            &snapshot,
            &RevisionPageCursor {
                captured_at_millis,
                revision_id: entry.revision_id.clone(),
            },
        ))
    } else {
        None
    };
    result.entries = entries;
    result.revision_count = total;
    let trust_set = crate::cli::common::discover_trust_set(repo);
    let subject_oids = result
        .entries
        .iter()
        .filter_map(|entry| entry.git_provenance.as_ref())
        .filter_map(|provenance| commit_subject_oids(&provenance.source, &provenance.target))
        .collect::<BTreeSet<_>>();
    let commit_subjects = git_commit_subjects(repo, &subject_oids).unwrap_or_default();
    let overviews = revision_overviews(repo, &result.entries, &trust_set, snapshot_summaries)?;
    let entries = {
        let span = tracing::debug_span!(
            "shore.inspect.revisions.to_entry_documents",
            revision_count = result.entries.len()
        );
        let _guard = span.enter();
        to_unit_entry_documents(result.entries, overviews, &commit_subjects)?
    };
    let payload = RevisionsPayload {
        schema: REVISION_PAGE_SCHEMA,
        event_set_hash: Some(snapshot.clone()),
        projection_stamp: None,
        event_count: result.event_count,
        revision_count: result.revision_count,
        entries,
        diagnostics: result.diagnostics,
        as_of: snapshot,
        next,
    };
    let span = tracing::debug_span!("shore.inspect.revisions.serialize_json");
    let _guard = span.enter();
    serde_json::to_string(&payload)
        .map(RoutedJson::Ok)
        .map_err(|error| error.to_string())
}

fn serialize_derived_revisions_page(
    repo: &Path,
    page: DerivedRevisionPage,
) -> Result<String, String> {
    let subject_oids = page
        .result
        .entries
        .iter()
        .filter_map(|entry| entry.git_provenance.as_ref())
        .filter_map(|provenance| commit_subject_oids(&provenance.source, &provenance.target))
        .collect::<BTreeSet<_>>();
    let commit_subjects = git_commit_subjects(repo, &subject_oids).unwrap_or_default();
    let overviews = selected_revision_overview_documents(&page.result.entries, &page.overviews)?;
    let entries = to_unit_entry_documents(page.result.entries, overviews, &commit_subjects)?;
    let payload = RevisionsPayload {
        schema: REVISION_PAGE_SCHEMA,
        event_set_hash: None,
        projection_stamp: Some(page.projection_stamp),
        event_count: page.result.event_count,
        revision_count: page.result.revision_count,
        entries,
        diagnostics: page.result.diagnostics,
        as_of: page.as_of,
        next: page.next,
    };
    #[cfg(feature = "longitudinal-counting")]
    pointbreak::bench_support::longitudinal::set_retained_serialized_response_cache_bytes(0);
    serde_json::to_string(&payload).map_err(|error| error.to_string())
}

fn selected_revision_overview_documents(
    entries: &[RevisionListEntry],
    overviews: &BTreeMap<RevisionId, RevisionOverview>,
) -> Result<BTreeMap<String, RevisionEntryOverviewDocument>, String> {
    entries
        .iter()
        .map(|entry| {
            let revision_id = entry.revision_id.as_str().to_owned();
            let overview = overviews
                .get(&entry.revision_id)
                .ok_or_else(|| format!("revision overview not available: {revision_id}"))?;
            Ok((
                revision_id,
                RevisionEntryOverviewDocument {
                    overview: revision_overview_document(overview, &entry.captured_at),
                    diagnostics: overview.diagnostics.clone(),
                },
            ))
        })
        .collect()
}

/// The supersession-DAG threads (the connected components of the supersession
/// graph, labeled domain-side), each with its competing heads and superseded
/// revisions. Fork-tolerant: never a null head, never a "malformed" error.
pub(super) fn threads_json(repo: &Path) -> Result<String, String> {
    let span = tracing::debug_span!("shore.inspect.api.threads_json");
    let _guard = span.enter();

    let (events, display_diagnostics) = {
        let span = tracing::debug_span!("shore.inspect.threads.read_events_for_display");
        let _guard = span.enter();
        read_events_for_display(repo).map_err(|error| error.to_string())?
    };
    let state = {
        let span = tracing::debug_span!("shore.inspect.threads.session_state");
        let _guard = span.enter();
        SessionState::from_events(&events).map_err(|error| error.to_string())?
    };
    let view = {
        let span = tracing::debug_span!("shore.inspect.threads.supersession_view");
        let _guard = span.enter();
        // Threads follow Change-scoped replacement (ADR-0042), not the
        // proposal-borne edges alone.
        SupersessionView::replacement_from_events(&events).map_err(|error| error.to_string())?
    };

    let threads = {
        let span = tracing::debug_span!(
            "shore.inspect.threads.thread_documents",
            component_count = view.components.len()
        );
        let _guard = span.enter();
        #[cfg(feature = "longitudinal-counting")]
        pointbreak::bench_support::longitudinal::record_projection_rebuild();
        view.components
            .iter()
            .map(|component| thread_document(component, &view))
            .collect::<Result<Vec<_>, String>>()?
    };

    // Build everything that borrows `view` before moving `view.diagnostics` out.
    let supersedes = revision_edge_map(&view.supersedes);
    let superseded_by = revision_edge_map(&view.superseded_by);
    let classification = revision_classification(&view);

    let mut diagnostics = view.diagnostics;
    diagnostics.extend(display_diagnostics);
    let payload = ThreadsPayload {
        schema: "pointbreak.inspect-threads",
        event_set_hash: state.event_set_hash,
        projection_stamp: None,
        event_count: state.event_count,
        thread_count: threads.len(),
        threads,
        supersedes,
        superseded_by,
        revision_classification: classification,
        diagnostics,
    };
    let span = tracing::debug_span!("shore.inspect.threads.serialize_json");
    let _guard = span.enter();
    serde_json::to_string(&payload).map_err(|error| error.to_string())
}

pub(super) fn routed_threads_json(
    repo: &Path,
    derived: &DerivedHistoryAccess,
) -> Result<RoutedJson, String> {
    if !derived.is_active() {
        return threads_json(repo).map(RoutedJson::Ok);
    }
    match derived.threads()? {
        DerivedThreadsRoute::Off => threads_json(repo).map(RoutedJson::Ok),
        DerivedThreadsRoute::Ready(threads) => {
            serialize_derived_threads_payload(threads).map(RoutedJson::Ok)
        }
        DerivedThreadsRoute::Unavailable(status) => Ok(RoutedJson::Unavailable(status)),
    }
}

fn serialize_derived_threads_payload(derived: DerivedThreads) -> Result<String, String> {
    let view = derived.supersession;
    let threads = view
        .components
        .iter()
        .map(|component| thread_document(component, &view))
        .collect::<Result<Vec<_>, String>>()?;
    let payload = ThreadsPayload {
        schema: "pointbreak.inspect-threads",
        event_set_hash: None,
        projection_stamp: Some(derived.projection_stamp),
        event_count: derived.event_count,
        thread_count: threads.len(),
        threads,
        supersedes: revision_edge_map(&view.supersedes),
        superseded_by: revision_edge_map(&view.superseded_by),
        revision_classification: revision_classification(&view),
        diagnostics: derived.diagnostics,
    };
    serde_json::to_string(&payload).map_err(|error| error.to_string())
}

/// The wire document for one supersession component: the one spelling of
/// heads/superseded/competing/layout, shared by the `/api/threads` payload and
/// the fork-gated `revisionSupersession` block on `/api/revisions/{id}`.
fn thread_document(
    component: &BTreeSet<RevisionId>,
    view: &SupersessionView,
) -> Result<ThreadDocument, String> {
    let heads: Vec<String> = component
        .intersection(&view.heads)
        .map(|revision| revision.as_str().to_owned())
        .collect();
    let superseded: Vec<String> = component
        .intersection(&view.superseded)
        .map(|revision| revision.as_str().to_owned())
        .collect();
    Ok(ThreadDocument {
        revisions: component
            .iter()
            .map(|revision| revision.as_str().to_owned())
            .collect(),
        competing: heads.len() > 1,
        heads,
        superseded,
        laid_out: thread_layout(component, view)?,
    })
}

/// The attention projection served to the web client. Re-derives per request from
/// `repo` like its neighbors — no caching, pull-only. The library `AttentionItem`
/// serializes directly (same single-spelling reuse as `RevisionListEntry`), so
/// there is no parallel DTO. An optional revision scope narrows the items to the
/// headless `item_covers_scope` semantics: the revision's anchored items plus
/// thread-scoped items whose component covers it. `None` is unchanged.
pub(super) fn attention_json(repo: &Path, revision: Option<&str>) -> Result<String, String> {
    let span = tracing::debug_span!("shore.inspect.api.attention_json");
    let _guard = span.enter();

    let mut options = AttentionListOptions::new(repo);
    if let Some(revision) = revision {
        options = options.with_revision(RevisionId::new(revision.to_owned()));
    }
    let result = list_attention(options).map_err(|error| error.to_string())?;
    let payload = AttentionPayload {
        schema: "pointbreak.inspect-attention",
        event_set_hash: Some(result.event_set_hash),
        projection_stamp: None,
        event_count: result.event_count,
        items: result.items,
        diagnostics: result.diagnostics,
    };
    serde_json::to_string(&payload).map_err(|error| error.to_string())
}

pub(super) fn routed_attention_json(
    repo: &Path,
    derived: &DerivedHistoryAccess,
    revision: Option<&str>,
) -> Result<RoutedJson, String> {
    if !derived.is_active() {
        return attention_json(repo, revision).map(RoutedJson::Ok);
    }
    let revision = revision.map(|revision| RevisionId::new(revision.to_owned()));
    match derived.attention(revision.as_ref())? {
        DerivedAttentionRoute::Off => {
            attention_json(repo, revision.as_ref().map(RevisionId::as_str)).map(RoutedJson::Ok)
        }
        DerivedAttentionRoute::Ready(attention) => {
            serialize_derived_attention_payload(attention).map(RoutedJson::Ok)
        }
        DerivedAttentionRoute::Unavailable(status) => Ok(RoutedJson::Unavailable(status)),
    }
}

fn serialize_derived_attention_payload(derived: DerivedAttention) -> Result<String, String> {
    serde_json::to_string(&AttentionPayload {
        schema: "pointbreak.inspect-attention",
        event_set_hash: None,
        projection_stamp: Some(derived.projection_stamp),
        event_count: derived.event_count,
        items: derived.items,
        diagnostics: derived.diagnostics,
    })
    .map_err(|error| error.to_string())
}

/// The short display form the client paints inside a DAG node (`shortId`): the
/// segment after the last `:`, capped at 12 chars. Used only to size the layout
/// boxes to the painted text; the node id is unaffected.
fn short_node_label(id: &str) -> String {
    let tail = id.rsplit(':').next().unwrap_or("");
    tail.chars().take(12).collect()
}

/// Namespace-preserving short form painted by the Change-aware SVG renderer.
/// The server uses the same label for mmdflux sizing so the thin client never
/// paints text wider than the authoritative node geometry.
fn short_graph_ref(id: &str) -> String {
    const NAMESPACE_MAX_BYTES: usize = 24;
    const FALLBACK_MAX_BYTES: usize = 32;

    let parts = id.split(':').collect::<Vec<_>>();
    let digest = match parts.as_slice() {
        [_, "sha256", digest]
        | [_, "git", "sha256", digest]
        | [_, "worktree", "sha256", digest]
            if digest.len() >= 6 && digest.chars().all(|ch| ch.is_ascii_hexdigit()) =>
        {
            Some(*digest)
        }
        _ => None,
    };
    if let Some(digest) = digest {
        let namespace = utf8_prefix(parts[0], NAMESPACE_MAX_BYTES);
        return format!(
            "{}:{}",
            namespace,
            digest.chars().take(8).collect::<String>()
        );
    }
    if let Some(digest) = id.strip_prefix("sha256:")
        && digest.len() >= 8
        && digest.chars().all(|ch| ch.is_ascii_hexdigit())
    {
        return format!("sha256:{}", digest.chars().take(8).collect::<String>());
    }
    if id.len() == 40 && id.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return id.chars().take(10).collect();
    }
    if let Some((namespace, _)) = id.split_once(':') {
        let namespace = utf8_prefix(namespace, NAMESPACE_MAX_BYTES);
        let fragment = utf8_prefix(id.rsplit(':').next().unwrap_or(""), 12);
        if !namespace.is_empty() && !fragment.is_empty() {
            return format!("{namespace}:{fragment}");
        }
    }
    utf8_prefix(id, FALLBACK_MAX_BYTES)
}

fn utf8_prefix(value: &str, max_bytes: usize) -> String {
    let mut end = value.len().min(max_bytes);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

fn change_revision_graph_node_label(
    revision_id: &str,
    is_current: bool,
    is_member: bool,
) -> String {
    let mut parts = Vec::with_capacity(3);
    if is_current {
        parts.push("current".to_owned());
    }
    if !is_member {
        parts.push("context".to_owned());
    }
    parts.push(short_graph_ref(revision_id));
    parts.join(" · ")
}

fn fact_graph_node_label(family: &str, fact_id: &str) -> String {
    format!(
        "{} · {}",
        utf8_prefix(&family.replace('_', " "), 32),
        short_graph_ref(fact_id)
    )
}

/// One node fed to `layout_supersession_graph`: an opaque id, the short label used
/// to SIZE the box (never for identity), and the projection-derived head/superseded
/// standing. Node-id-agnostic — shared by the revision and fact adapters.
struct SupersessionLayoutNode {
    id: String,
    label: String,
    is_head: bool,
    is_superseded: bool,
}

/// One directed supersession edge fed to the layout: `from` supersedes `to`, tagged
/// with its relation kind (the tagged-edge model).
struct SupersessionLayoutEdge {
    from: String,
    to: String,
    kind: Option<&'static str>,
}

/// Lay out a supersession graph server-side via `mmdflux`, node-id-agnostic. One
/// node per input (insertion order = input order, so callers control column
/// stability), one edge `from -> to` (from supersedes to). Normalizes to a (0,0)
/// origin over the content bounding box, inset by `NODE_STROKE_MARGIN`. The engine
/// never sees the id's meaning; the label only sizes the box.
fn layout_supersession_graph(
    nodes: &[SupersessionLayoutNode],
    edges: &[SupersessionLayoutEdge],
) -> Result<ThreadLayout, String> {
    let mut graph = Graph::new(Direction::TopDown);
    for node in nodes {
        // Size the box to the SHORT form the client actually paints, not the full
        // id — otherwise mmdflux measures the long id and the boxes (and the whole
        // graph) blow up, so the painted short text scales tiny. The node id still
        // round-trips verbatim; the label only drives sizing.
        graph.add_node(Node::new(node.id.as_str()).with_label(node.label.clone()));
    }
    for edge in edges {
        graph.add_edge(Edge::new(edge.from.as_str(), edge.to.as_str()));
    }
    let laid =
        layout_graph(&graph, &LayoutOptions::default()).map_err(|error| error.to_string())?;

    let kinds: std::collections::HashMap<(&str, &str), Option<&'static str>> = edges
        .iter()
        .map(|e| ((e.from.as_str(), e.to.as_str()), e.kind))
        .collect();
    let is_head = |id: &str| nodes.iter().any(|n| n.id.as_str() == id && n.is_head);
    let is_superseded = |id: &str| nodes.iter().any(|n| n.id.as_str() == id && n.is_superseded);

    // mmdflux's bounds are extents not guaranteed to start at the origin, so
    // shift to a (0,0) top-left over the real content and emit the content
    // extent (max - min), not laid.width/height directly. Inset by a margin so a
    // node stroke (drawn CENTERED on the box edge, up to ~half a stroke-width
    // outside the box) is not clipped at the viewBox edge.
    let (min_x, min_y, max_x, max_y) = content_bounds(&laid);
    let (origin_x, origin_y) = (min_x - NODE_STROKE_MARGIN, min_y - NODE_STROKE_MARGIN);
    Ok(ThreadLayout {
        nodes: laid
            .nodes
            .iter()
            .map(|n| LaidOutNodeWire {
                id: n.id.clone(),
                x: n.center.x - origin_x,
                y: n.center.y - origin_y,
                w: n.width,
                h: n.height,
                is_head: is_head(&n.id),
                is_superseded: is_superseded(&n.id),
            })
            .collect(),
        edges: laid
            .edges
            .iter()
            .map(|e| LaidOutEdgeWire {
                from: e.from.clone(),
                to: e.to.clone(),
                path: e
                    .points
                    .iter()
                    .map(|p| [p.x - origin_x, p.y - origin_y])
                    .collect(),
                kind: kinds
                    .get(&(e.from.as_str(), e.to.as_str()))
                    .copied()
                    .flatten(),
            })
            .collect(),
        bounds: LayoutBounds {
            w: (max_x - min_x) + 2.0 * NODE_STROKE_MARGIN,
            h: (max_y - min_y) + 2.0 * NODE_STROKE_MARGIN,
        },
    })
}

/// Lay out one revision supersession thread by adapting it onto the generic
/// `layout_supersession_graph` core. The graph is `TopDown`, one node per revision
/// (iterated over the `BTreeSet` component for stable columns), one edge `B -> A`
/// for each `A` that `B` supersedes (so `from` supersedes `to`). The engine ranks
/// in-degree-0 heads as equal rank-0 peers, so competing heads stay equal by
/// construction. `isHead`/`isSuperseded` come from the projection, not the engine.
/// Revision edges carry no `kind`, so the `/api/threads` wire is byte-identical.
fn thread_layout(
    component: &BTreeSet<RevisionId>,
    view: &SupersessionView,
) -> Result<ThreadLayout, String> {
    let nodes: Vec<SupersessionLayoutNode> = component
        .iter()
        .map(|revision| SupersessionLayoutNode {
            id: revision.as_str().to_owned(),
            label: short_node_label(revision.as_str()),
            is_head: view.heads.contains(revision),
            is_superseded: view.superseded.contains(revision),
        })
        .collect();
    let mut edges = Vec::new();
    for revision in component {
        if let Some(targets) = view.supersedes.get(revision) {
            for target in targets {
                if component.contains(target) {
                    edges.push(SupersessionLayoutEdge {
                        from: revision.as_str().to_owned(),
                        to: target.as_str().to_owned(),
                        kind: None,
                    });
                }
            }
        }
    }
    layout_supersession_graph(&nodes, &edges)
}

/// Padding (user units) added around the content on every side so a node box's
/// centered stroke — widest on a selected/focused node — is never clipped at the
/// viewBox edge. Comfortably covers the largest stroke the client paints.
const NODE_STROKE_MARGIN: f64 = 4.0;

/// The content bounding box over node boxes (center +/- half-size) and routed
/// edge points. Falls back to the engine's own extent for an empty graph.
fn content_bounds(laid: &LaidOutGraph) -> (f64, f64, f64, f64) {
    let (mut min_x, mut min_y) = (f64::INFINITY, f64::INFINITY);
    let (mut max_x, mut max_y) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for n in &laid.nodes {
        min_x = min_x.min(n.center.x - n.width / 2.0);
        max_x = max_x.max(n.center.x + n.width / 2.0);
        min_y = min_y.min(n.center.y - n.height / 2.0);
        max_y = max_y.max(n.center.y + n.height / 2.0);
    }
    for e in &laid.edges {
        for p in &e.points {
            min_x = min_x.min(p.x);
            max_x = max_x.max(p.x);
            min_y = min_y.min(p.y);
            max_y = max_y.max(p.y);
        }
    }
    if min_x.is_finite() {
        (min_x, min_y, max_x, max_y)
    } else {
        (0.0, 0.0, laid.width, laid.height)
    }
}

/// Classify every known revision (head / superseded / isolated) with its direct
/// superseders and predecessors, from the supersession projection. The state
/// derivation is the shared `revision_supersession_classification`; this wire
/// map keeps only the edge-list shaping and `RevisionId -> String` keying.
/// Deterministic: built from `BTreeMap`/`BTreeSet`, keyed into a
/// `BTreeMap<String, _>`.
fn revision_classification(view: &SupersessionView) -> BTreeMap<String, RevisionClassification> {
    revision_supersession_classification(view)
        .into_iter()
        .map(|(revision, facet)| {
            let superseded_by = view
                .superseded_by
                .get(&revision)
                .map(|s| s.iter().map(|r| r.as_str().to_owned()).collect())
                .unwrap_or_default();
            let supersedes = view
                .supersedes
                .get(&revision)
                .map(|s| s.iter().map(|r| r.as_str().to_owned()).collect())
                .unwrap_or_default();
            (
                revision.as_str().to_owned(),
                RevisionClassification {
                    state: facet.state,
                    superseded_by,
                    supersedes,
                },
            )
        })
        .collect()
}

/// Flatten the projection's `RevisionId -> {RevisionId}` adjacency into a wire
/// map of id strings, dropping any empty entry so only revisions that actually
/// carry an edge appear.
fn revision_edge_map(
    edges: &std::collections::BTreeMap<RevisionId, std::collections::BTreeSet<RevisionId>>,
) -> BTreeMap<String, Vec<String>> {
    edges
        .iter()
        .filter(|(_, targets)| !targets.is_empty())
        .map(|(revision, targets)| {
            (
                revision.as_str().to_owned(),
                targets.iter().map(|t| t.as_str().to_owned()).collect(),
            )
        })
        .collect()
}

/// The captured diff snapshot for one Revision, by snapshot id and optional bound
/// object artifact content hash.
///
/// Reads the immutable object artifact through the validated read path
/// (`read_object_artifact` recomputes and checks the content hash), so the
/// inspector renders exactly the frozen diff that was reviewed.
///
/// The wire shape redacts the hash-baked `target.worktreeRoot` after
/// validation: a linked inspector serves snapshots captured in sibling
/// worktrees, and their raw absolute paths must not reach other readers. The
/// stored artifact is untouched, so `contentHashScope: "stored-artifact"`
/// records that `contentHash` covers the stored bytes (including the redacted
/// field) — consumers re-validate by fetching the artifact, not by hashing
/// this wire JSON.
pub(super) fn snapshot_json(
    repo: &Path,
    snapshot_id: &str,
    content_hash: Option<&str>,
    cache: Option<&RwLock<HighlightCache>>,
) -> Result<String, String> {
    if snapshot_id.is_empty() {
        return Err("missing snapshot id".to_owned());
    }
    let object_id = ObjectId::new(snapshot_id.to_owned());
    let artifact = match content_hash {
        Some(content_hash) => read_bound_object_artifact(repo, &object_id, content_hash),
        None => read_object_artifact(repo, &object_id),
    }
    .map_err(|error| {
        // Keep the full error (which may include the internal artifact path)
        // in the server trace, but return a path-free message to the client.
        tracing::debug!(
            error = %error,
            snapshot = snapshot_id,
            content_hash,
            "inspect_snapshot_read_failed"
        );
        format!("snapshot not found or unreadable: {snapshot_id}")
    })?;
    // Key the cache on the VALIDATED artifact's content hash, never the raw request param: the read
    // above already decoded and hash-checked the artifact, so a cache hit cannot bypass that check.
    let cache_key = artifact.content_hash.clone();
    if let Some(cache) = cache
        && let Some(cached) = cache.read().ok().and_then(|cache| cache.get(&cache_key))
    {
        return Ok(cached);
    }
    // Retag only the served envelope and add presentation spans to copied rows.
    // The validated at-rest artifact and its content hash remain untouched.
    let document = review_snapshot_document(&artifact);
    let body = serde_json::to_string(&document).map_err(|error| error.to_string())?;
    // Content-addressed: the body is immutable for this hash, so caching needs no invalidation.
    if let Some(cache) = cache
        && let Ok(mut cache) = cache.write()
    {
        cache.put(&cache_key, body.clone());
    }
    Ok(body)
}

/// The full composite projection for one Revision.
///
/// Build the fork-gated fact graphs for one revision from its show result. A
/// layout error degrades that fact type to `None` (advisory, best-effort — never
/// fails the composite page).
fn fact_supersession_document(result: &RevisionShowResult) -> FactSupersessionDocument {
    let assessments = matches!(
        result.current_assessment.status,
        CurrentAssessmentStatus::Ambiguous(_)
    )
    .then(|| assessment_fact_graph(&result.assessments))
    .flatten();

    let observations = result
        .observations
        .iter()
        .any(|o| o.status == ObservationStatus::Superseded)
        .then(|| observation_fact_graph(&result.observations))
        .flatten();

    FactSupersessionDocument {
        assessments,
        observations,
    }
}

fn assessment_fact_graph(assessments: &[AssessmentView]) -> Option<FactGraphDocument> {
    let ids: std::collections::BTreeSet<&str> = assessments.iter().map(|a| a.id.as_str()).collect();
    let nodes: Vec<SupersessionLayoutNode> = assessments
        .iter()
        .map(|a| SupersessionLayoutNode {
            id: a.id.as_str().to_owned(),
            label: short_node_label(a.id.as_str()),
            is_head: a.status == AssessmentRecordStatus::Current,
            is_superseded: a.status == AssessmentRecordStatus::Replaced,
        })
        .collect();
    let mut edges = Vec::new();
    for a in assessments {
        for replaced in &a.replaces {
            if ids.contains(replaced.as_str()) {
                edges.push(SupersessionLayoutEdge {
                    from: a.id.as_str().to_owned(),
                    to: replaced.as_str().to_owned(),
                    kind: Some("replaces"),
                });
            }
        }
    }
    layout_or_log(&nodes, &edges, "assessment")
}

fn observation_fact_graph(observations: &[ObservationView]) -> Option<FactGraphDocument> {
    let ids: std::collections::BTreeSet<&str> =
        observations.iter().map(|o| o.id.as_str()).collect();
    let nodes: Vec<SupersessionLayoutNode> = observations
        .iter()
        .map(|o| SupersessionLayoutNode {
            id: o.id.as_str().to_owned(),
            label: short_node_label(o.id.as_str()),
            is_head: o.status == ObservationStatus::Active,
            is_superseded: o.status == ObservationStatus::Superseded,
        })
        .collect();
    let mut edges = Vec::new();
    for o in observations {
        for superseded in &o.supersedes {
            if ids.contains(superseded.as_str()) {
                edges.push(SupersessionLayoutEdge {
                    from: o.id.as_str().to_owned(),
                    to: superseded.as_str().to_owned(),
                    kind: Some("supersedes"),
                });
            }
        }
    }
    layout_or_log(&nodes, &edges, "observation")
}

fn layout_or_log(
    nodes: &[SupersessionLayoutNode],
    edges: &[SupersessionLayoutEdge],
    kind: &str,
) -> Option<FactGraphDocument> {
    match layout_supersession_graph(nodes, edges) {
        Ok(laid_out) => Some(FactGraphDocument { laid_out }),
        Err(error) => {
            tracing::debug!(error = %error, fact_kind = kind, "fact_supersession_layout_failed");
            None
        }
    }
}

/// Splice the inspector-private `factSupersession` field into the composite value.
/// A no-op (omits the key) when neither fact type forks, so the wire stays
/// byte-identical for the common case.
fn splice_fact_supersession(
    value: &mut serde_json::Value,
    doc: FactSupersessionDocument,
) -> Result<(), String> {
    if doc.is_empty() {
        return Ok(());
    }
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "factSupersession".to_owned(),
            serde_json::to_value(&doc).map_err(|error| error.to_string())?,
        );
    }
    Ok(())
}

/// The revision's supersession component as a wire document, or `None` when the
/// component is a singleton (fork-gated: an absent key keeps a linear,
/// never-recaptured revision's wire byte-identical).
fn revision_supersession_document(
    view: &SupersessionView,
    revision_id: &RevisionId,
) -> Result<Option<ThreadDocument>, String> {
    let Some(component) = view.component_of(revision_id) else {
        return Ok(None);
    };
    if component.len() <= 1 {
        return Ok(None);
    }
    thread_document(component, view).map(Some)
}

/// Splice the inspector-private `revisionSupersession` field into the composite
/// value. A no-op (omits the key) when the block is `None`, so the wire stays
/// byte-identical for the singleton-component case.
fn splice_revision_supersession(
    value: &mut serde_json::Value,
    block: Option<ThreadDocument>,
) -> Result<(), String> {
    let Some(block) = block else {
        return Ok(());
    };
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "revisionSupersession".to_owned(),
            serde_json::to_value(&block).map_err(|error| error.to_string())?,
        );
    }
    Ok(())
}

fn splice_validation_continuity(
    value: &mut serde_json::Value,
    continuity: ValidationContinuityView,
) -> Result<(), String> {
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "validationContinuity".to_owned(),
            serde_json::to_value(continuity).map_err(|error| error.to_string())?,
        );
    }
    Ok(())
}

/// Reuses the `pointbreak.review-revision` document shape the
/// `pointbreak revision show` command builds, while scoping diagnostics to the
/// addressed supersession component. The CLI remains a store-wide audit
/// surface; an Inspector detail page must not repeat unrelated store warnings
/// or grow with unrelated history.
pub(super) fn revision_json(repo: &Path, revision_id: &str) -> Result<String, String> {
    if revision_id.is_empty() {
        return Err("missing revision id".to_owned());
    }
    let result =
        show_revision_for_inspector(revision_show_options(repo, revision_id)).map_err(|error| {
            tracing::debug!(error = %error, revision = revision_id, "inspect_unit_read_failed");
            format!("revision not found or unreadable: {revision_id}")
        })?;
    serialize_revision_result(repo, revision_id, result, None, None)
}

pub(super) fn routed_revision_json(
    repo: &Path,
    derived: &DerivedHistoryAccess,
    revision_id: &str,
) -> Result<RoutedJson, String> {
    if revision_id.is_empty() {
        return Err("missing revision id".to_owned());
    }
    if !derived.is_active() {
        return revision_json(repo, revision_id).map(RoutedJson::Ok);
    }
    let revision = RevisionId::new(revision_id.to_owned());
    match derived.revision_detail(&revision, revision_show_options(repo, revision_id))? {
        DerivedRevisionDetailRoute::Off | DerivedRevisionDetailRoute::ExactFallback => {
            revision_json(repo, revision_id).map(RoutedJson::Ok)
        }
        DerivedRevisionDetailRoute::Ready(None) => {
            Err(format!("revision not found or unreadable: {revision_id}"))
        }
        DerivedRevisionDetailRoute::Ready(Some(detail)) => {
            serialize_derived_revision_payload(repo, revision_id, *detail).map(RoutedJson::Ok)
        }
    }
}

fn revision_show_options(repo: &Path, revision_id: &str) -> RevisionShowOptions {
    let mut show_options = RevisionShowOptions::new(repo)
        .with_revision_id(RevisionId::new(revision_id.to_owned()))
        // The inspector addresses a specific revision by id (e.g. a superseded
        // DAG node), so resolve it exactly rather than forward-resolving to a
        // thread head (which errors on a competing fork).
        .with_exact(true)
        .with_include_body(true)
        .with_read_for_display(true)
        .with_verification_policy(EventVerificationPolicy::advisory())
        .with_trust_set(crate::cli::common::discover_trust_set(repo))
        .with_actor_attributes(crate::cli::common::discover_actor_attributes(repo));
    if let Some(map) = crate::cli::common::discover_delegation_map(repo) {
        show_options = show_options.with_delegation_map(map);
    }
    show_options
}

fn serialize_derived_revision_payload(
    repo: &Path,
    revision_id: &str,
    detail: DerivedRevisionDetail,
) -> Result<String, String> {
    serialize_revision_result(
        repo,
        revision_id,
        detail.result,
        Some(&detail.supersession),
        Some(detail.projection_stamp),
    )
}

fn serialize_revision_result(
    repo: &Path,
    revision_id: &str,
    result: RevisionShowResult,
    selected_supersession: Option<&SupersessionView>,
    projection_stamp: Option<String>,
) -> Result<String, String> {
    // Thread the typed endpoints and the commit-range view out before
    // `revision_show_document` consumes `result`, then splice the additive
    // `targetDisplay` into the serialized document.
    let commit_range = result.commit_range.clone();
    let subject_oids = result
        .revision
        .git_provenance
        .as_ref()
        .and_then(|provenance| commit_subject_oids(&provenance.source, &provenance.target))
        .into_iter()
        .collect::<BTreeSet<_>>();
    let commit_subjects = git_commit_subjects(repo, &subject_oids).unwrap_or_default();
    let target_display = revision_target_display(
        result.revision.git_provenance.as_ref(),
        &commit_range,
        &commit_subjects,
    );
    let head_oid = result
        .revision
        .git_provenance
        .as_ref()
        .and_then(|provenance| match &provenance.base {
            ReviewEndpoint::GitCommit { commit_oid, .. } => Some(commit_oid.clone()),
            ReviewEndpoint::GitTree { .. }
            | ReviewEndpoint::GitIndex { .. }
            | ReviewEndpoint::GitWorkingTree { .. } => None,
        });
    // Build the inspector-private fact graphs while `result` is still live; it is
    // moved into `revision_show_document` below.
    let fact_supersession = fact_supersession_document(&result);
    let validation_continuity = classify_validation_continuity(&result.validation_checks);
    // The revision-level supersession component, from the same event read
    // `threads_json` performs. Advisory like the fact graphs: a read or layout
    // failure omits the block, never fails the composite page.
    let revision_supersession = match selected_supersession {
        Some(view) => revision_supersession_document(view, &result.revision.id),
        None => read_events_for_display(repo)
            .map_err(|error| error.to_string())
            .and_then(|(events, _)| {
                SupersessionView::from_events(&events).map_err(|error| error.to_string())
            })
            .and_then(|view| revision_supersession_document(&view, &result.revision.id)),
    }
    .unwrap_or_else(|error| {
        tracing::debug!(error = %error, revision = revision_id, "revision_supersession_block_failed");
        None
    });
    let document = revision_show_document(result);
    let mut value = serde_json::to_value(&document).map_err(|error| error.to_string())?;
    splice_target_display(&mut value, target_display)?;
    splice_validation_continuity(&mut value, validation_continuity)?;
    splice_fact_supersession(&mut value, fact_supersession)?;
    splice_revision_supersession(&mut value, revision_supersession)?;

    splice_repository_liveness(&mut value, &commit_range, repo, head_oid.as_deref())?;
    if let Some(projection_stamp) = projection_stamp
        && let Some(object) = value.as_object_mut()
    {
        object.remove("eventSetHash");
        object.insert(
            "projectionStamp".to_owned(),
            serde_json::Value::String(projection_stamp),
        );
    }

    serde_json::to_string(&value).map_err(|error| error.to_string())
}

/// Best-effort repository join for revision detail. A Git failure is an honest
/// absence: no liveness field and no live-branch claim. One successful
/// enrichment feeds both Inspector-private consumers.
fn splice_repository_liveness(
    document: &mut serde_json::Value,
    commit_range: &RevisionCommitRangeView,
    repo: &Path,
    head_oid: Option<&str>,
) -> Result<(), String> {
    let integration_ref = effective_integration_ref(repo, None);
    let Ok(mut enrichment) = enrich_liveness(commit_range, repo, integration_ref.as_deref()) else {
        return Ok(());
    };
    // Ref continuity rides the same block (current/advanced/rewritten/moved/
    // deleted per recorded ref); its `ref_rewritten` diagnostics join the
    // enrichment's before the splice moves them into the top-level array —
    // the same composition `revision show` performs on the CLI document.
    let continuity = diagnose_ref_continuity(commit_range, repo);
    enrichment.ref_continuity = continuity.refs;
    enrichment.diagnostics.extend(continuity.diagnostics);
    if let Some(head_oid) = head_oid
        && let Some(live_branch) = resolve_head_live_branch(&enrichment, head_oid)
    {
        set_head_live_branch(document, live_branch);
    }
    splice_commit_range_liveness(document, enrichment)
}

/// Splice repository-borne liveness into the Inspector-private commit-range
/// block and merge enrichment diagnostics into the existing top-level array,
/// matching `revision show` without changing its shared document builder.
fn splice_commit_range_liveness(
    document: &mut serde_json::Value,
    mut enrichment: LivenessEnrichment,
) -> Result<(), String> {
    let enrichment_diagnostics = std::mem::take(&mut enrichment.diagnostics);
    if let Some(commit_range) = document
        .get_mut("commitRange")
        .and_then(|commit_range| commit_range.as_object_mut())
    {
        commit_range.insert(
            "liveness".to_owned(),
            serde_json::to_value(enrichment).map_err(|error| error.to_string())?,
        );
    }
    if !enrichment_diagnostics.is_empty()
        && let Some(diagnostics) = document
            .get_mut("diagnostics")
            .and_then(|diagnostics| diagnostics.as_array_mut())
    {
        for diagnostic in enrichment_diagnostics {
            diagnostics.push(serde_json::to_value(diagnostic).map_err(|error| error.to_string())?);
        }
    }
    Ok(())
}

/// The branch a unit's head commit currently lives on, for the head display.
/// Prefers the displayed head commit's own liveness; when the head is not among
/// the unit's current commits (a commit-range base differs from its target),
/// falls back to the unit's single unambiguous live branch.
fn resolve_head_live_branch(enrichment: &LivenessEnrichment, head_oid: &str) -> Option<String> {
    if let Some(commit) = enrichment
        .per_commit
        .iter()
        .find(|commit| commit.commit_oid == head_oid)
    {
        return commit.live_branch.clone();
    }
    let mut labels = enrichment
        .per_commit
        .iter()
        .filter_map(|commit| commit.live_branch.clone());
    let first = labels.next()?;
    labels.all(|label| label == first).then_some(first)
}

/// Insert `liveBranch` into the spliced `revision.targetDisplay.head` object.
/// A no-op if the head block is absent (e.g. a working-tree base with no head).
fn set_head_live_branch(document: &mut serde_json::Value, live_branch: String) {
    if let Some(head) = document
        .get_mut("revision")
        .and_then(|revision| revision.get_mut("targetDisplay"))
        .and_then(|target_display| target_display.get_mut("head"))
        .and_then(|head| head.as_object_mut())
    {
        head.insert("liveBranch".to_owned(), live_branch.into());
    }
}

/// Cheap freshness probe for client-side auto-refresh polling.
///
/// Returns the event-log head marker (the event count) as `eventCount`, computed
/// without reading or decoding any event bytes. The client compares it across
/// polls and re-fetches only when it moves — replacing the old per-poll full read
/// and event-set-hash recompute. Default-off full reads retain `eventSetHash`;
/// active derived reads use their cursor-bound `projectionStamp`.
pub(super) fn freshness_json(
    repo: &Path,
    commit_graph_stamp: Option<String>,
) -> Result<String, String> {
    let event_count = event_log_head_marker(repo).map_err(|error| error.to_string())?;
    serde_json::to_string(&InspectFreshnessDocument::new(
        event_count,
        commit_graph_stamp,
    ))
    .map_err(|error| error.to_string())
}

pub(super) fn routed_freshness_json(
    repo: &Path,
    derived: &DerivedHistoryAccess,
    commit_graph_stamp: Option<String>,
) -> Result<String, String> {
    match derived.freshness()? {
        DerivedHistoryRoute::Off => freshness_json(repo, commit_graph_stamp),
        DerivedHistoryRoute::Ready(freshness) => serde_json::to_string(
            &InspectFreshnessDocument::new(freshness.event_count, commit_graph_stamp)
                .with_projection_stamp(freshness.projection_stamp),
        )
        .map_err(|error| error.to_string()),
        DerivedHistoryRoute::Unavailable(_) => {
            // Freshness alone is allowed its cheap authoritative detector. An
            // omitted projection stamp never labels the unavailable sidecar
            // current and the client still observes truth movement.
            freshness_json(repo, commit_graph_stamp)
        }
        DerivedHistoryRoute::ExhaustiveSearchFallback => {
            Err("freshness cannot request exhaustive search".to_owned())
        }
    }
}

/// The schema-tagged wire wrapper for the repo/store identity document. The
/// `StoreIdentity` fields are flattened alongside the `schema` tag, matching the
/// other `pointbreak.inspect-*` payload shapes.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct IdentityPayload {
    schema: &'static str,
    #[serde(flatten)]
    identity: StoreIdentity,
    /// The best-effort family-split advisory (ADR-0033, issue #404), verbatim
    /// from the same library signal `store status` and the CLI write seam
    /// surface. Absent when there is nothing to advise or the lookup fails —
    /// identity chrome never fails on it.
    #[serde(skip_serializing_if = "Option::is_none")]
    family_link_advisory: Option<String>,
}

/// The path-private repo/store identity the inspector chrome renders (issue #391):
/// the served repository, store placement, family, current worktree, and the opaque
/// store/context identities clients use for an exact local-server handshake. Derived
/// through the shared `store_identity` workflow, so it never leaks absolute paths.
pub(super) fn identity_json(repo: &Path) -> Result<String, String> {
    let identity =
        store_identity(StoreIdentityOptions::new(repo)).map_err(|error| error.to_string())?;
    let payload = IdentityPayload {
        schema: "pointbreak.inspect-identity",
        identity,
        family_link_advisory: pointbreak::session::family_link_advisory(repo)
            .ok()
            .flatten(),
    };
    serde_json::to_string(&payload).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use pointbreak::model::{
        EngagementId, EngagementType, JournalId, ObjectId, ReviewEndpoint, ReviewTargetRef,
        RevisionId, RevisionSource, TargetRef, WorktreeCaptureMode,
    };
    use pointbreak::session::event::{
        EventTarget, EventType, GitProvenance, Revision, ShoreEvent, WorkObjectProposal,
        WorkObjectProposedPayload, Writer,
    };
    use sha2::{Digest, Sha256};

    use super::*;

    #[test]
    fn derived_checkpoint_mismatch_returns_pinned_retryable_bytes() {
        let Some(ChangeV2Json::Retryable(body)) =
            derived_checkpoint_mismatch("generation-checkpoint", "session-checkpoint")
        else {
            panic!("unequal checkpoint identities must return a retryable response");
        };
        assert_eq!(
            body,
            r#"{"code":"projection_unstable","message":"derived Change generation moved between stamp and content acquisition; retry","retryable":true,"schema":"pointbreak.inspect-change-projection-error","version":1}"#
        );
    }

    #[test]
    fn derived_checkpoint_comparison_accepts_equal_identities() {
        assert!(derived_checkpoint_mismatch("same", "same").is_none());
    }

    #[test]
    fn bare_change_page_serialization_is_byte_identical_and_omits_next() {
        let document = serde_json::json!({
            "schema": "pointbreak.inspect-changes-page",
            "version": 1,
            "changes": [],
            "projectionStamp": "stamp"
        });
        let expected = serde_json::to_string(&document).unwrap();
        let ChangeV2Json::Ok(actual) = authoritative_paged_change_json(
            &document,
            super::super::change_page::Request::Bare,
            &super::super::change_page::PageTokenSigner::from_seed([3_u8; 32]),
        )
        .unwrap() else {
            panic!("bare document must remain an ordinary successful response")
        };
        assert_eq!(actual.as_bytes(), expected.as_bytes());
        assert!(!actual.contains("\"next\""));
    }

    #[test]
    fn default_off_new_count_wire_remains_byte_identical() {
        assert_eq!(
            zero_new_count_json().unwrap(),
            r#"{"schema":"pointbreak.inspect-history-new-count","newCount":0}"#
        );
    }

    #[test]
    fn active_history_wires_projection_stamp_without_event_set_hash() {
        let history: serde_json::Value = serde_json::from_str(
            &serialize_derived_history_payload(DerivedHistoryPage {
                projection_stamp: "sha256:projection".to_owned(),
                event_count: 3,
                entries: Vec::new(),
                facets: BTreeMap::new(),
                match_count: 0,
                offset: 0,
                match_index: None,
                diagnostics: Vec::new(),
                query_notices: Vec::new(),
                distinct_values: DistinctValues::default(),
            })
            .unwrap(),
        )
        .unwrap();
        let new_count: serde_json::Value = serde_json::from_str(
            &serialize_derived_new_count(DerivedHistoryNewCount {
                projection_stamp: "sha256:projection".to_owned(),
                new_count: 2,
            })
            .unwrap(),
        )
        .unwrap();

        assert_eq!(history["projectionStamp"], "sha256:projection");
        assert!(history.get("eventSetHash").is_none());
        assert_eq!(new_count["projectionStamp"], "sha256:projection");
    }

    #[test]
    fn active_revision_detail_wire_matches_default_off_except_for_projection_stamp() {
        let (repo, _, _) = captured_repo();
        let revision_id =
            list_revisions(RevisionListOptions::new(repo.path()).with_read_for_display(true))
                .unwrap()
                .entries
                .into_iter()
                .next()
                .unwrap()
                .revision_id;
        let result =
            show_revision_for_inspector(revision_show_options(repo.path(), revision_id.as_str()))
                .unwrap();
        let (events, _) = read_events_for_display(repo.path()).unwrap();
        let supersession = SupersessionView::from_events(&events).unwrap();
        let mut active: serde_json::Value = serde_json::from_str(
            &serialize_derived_revision_payload(
                repo.path(),
                revision_id.as_str(),
                DerivedRevisionDetail {
                    projection_stamp: "sha256:projection".to_owned(),
                    result,
                    supersession,
                },
            )
            .unwrap(),
        )
        .unwrap();
        let mut default_off: serde_json::Value =
            serde_json::from_str(&revision_json(repo.path(), revision_id.as_str()).unwrap())
                .unwrap();

        assert_eq!(active["projectionStamp"], "sha256:projection");
        assert!(active.get("eventSetHash").is_none());
        active.as_object_mut().unwrap().remove("projectionStamp");
        default_off.as_object_mut().unwrap().remove("eventSetHash");
        assert_eq!(active, default_off);
    }

    fn test_work_label() -> WorkLabel {
        WorkLabel {
            text: "working-tree changes".to_owned(),
            source: WorkLabelSource::SourceFallback,
        }
    }

    #[test]
    fn latest_activity_compares_mixed_timestamp_forms_by_instant() {
        let mut latest = Some(RevisionLatestActivityDocument {
            kind: "revision",
            title: "Revision captured".to_owned(),
            at: "unix-ms:0".to_owned(),
        });

        set_latest_activity(
            &mut latest,
            "observation",
            "Later observation".to_owned(),
            "1970-01-01T00:00:01Z".to_owned(),
        );

        let latest = latest.expect("latest activity");
        assert_eq!(latest.kind, "observation");
        assert_eq!(latest.at, "1970-01-01T00:00:01Z");
    }

    #[test]
    fn latest_activity_prefers_legal_instants_and_keeps_first_equal_instant() {
        let mut latest = Some(RevisionLatestActivityDocument {
            kind: "revision",
            title: "Malformed activity".to_owned(),
            at: "malformed".to_owned(),
        });

        set_latest_activity(
            &mut latest,
            "observation",
            "Legal activity".to_owned(),
            "unix-ms:1000".to_owned(),
        );
        set_latest_activity(
            &mut latest,
            "assessment",
            "Equal activity".to_owned(),
            "1970-01-01T00:00:01Z".to_owned(),
        );

        let latest = latest.expect("latest activity");
        assert_eq!(latest.kind, "observation");
        assert_eq!(latest.at, "unix-ms:1000");
    }

    #[test]
    fn revision_classification_marks_head_superseded_and_isolated() {
        use pointbreak::session::SupersessionView;
        // A <- B (B supersedes A), plus an isolated root Z.
        let view = SupersessionView::from_edges([
            (RevisionId::new("A"), vec![]),
            (RevisionId::new("B"), vec![RevisionId::new("A")]),
            (RevisionId::new("Z"), vec![]),
        ]);

        let map = revision_classification(&view);

        assert_eq!(map["B"].state, "head");
        assert_eq!(map["A"].state, "superseded");
        assert_eq!(map["A"].superseded_by, vec!["B".to_owned()]);
        assert_eq!(map["B"].supersedes, vec!["A".to_owned()]);
        assert_eq!(map["Z"].state, "isolated");
    }

    #[test]
    fn thread_layout_lays_out_a_fork_as_equal_peers() {
        use pointbreak::session::SupersessionView;
        // A superseded by two heads B and C: heads {B, C}, superseded {A}.
        let view = SupersessionView::from_edges([
            (RevisionId::new("A"), vec![]),
            (RevisionId::new("B"), vec![RevisionId::new("A")]),
            (RevisionId::new("C"), vec![RevisionId::new("A")]),
        ]);
        let component: std::collections::BTreeSet<RevisionId> =
            ["A", "B", "C"].into_iter().map(RevisionId::new).collect();

        let laid = thread_layout(&component, &view).expect("layout");

        // Topology, never pixels.
        assert_eq!(laid.nodes.len(), 3);
        let head_ids: Vec<&str> = laid
            .nodes
            .iter()
            .filter(|n| n.is_head)
            .map(|n| n.id.as_str())
            .collect();
        assert_eq!(head_ids.len(), 2, "two equal-peer heads: {head_ids:?}");
        assert!(head_ids.contains(&"B") && head_ids.contains(&"C"));
        let superseded: Vec<&str> = laid
            .nodes
            .iter()
            .filter(|n| n.is_superseded)
            .map(|n| n.id.as_str())
            .collect();
        assert_eq!(superseded, vec!["A"]);

        // Each edge B->A / C->A: `from` supersedes `to`, every edge points at A.
        assert_eq!(laid.edges.len(), 2);
        for e in &laid.edges {
            assert_eq!(e.to, "A");
            assert_ne!(e.from, "A");
            assert!(e.path.len() >= 2, "a routed polyline has >=2 points");
        }

        // Normalized to a (0,0) origin: every node box fits the emitted bounds.
        assert!(laid.bounds.w > 0.0 && laid.bounds.h > 0.0);
        for n in &laid.nodes {
            assert!(n.x - n.w / 2.0 >= -0.5 && n.x + n.w / 2.0 <= laid.bounds.w + 0.5);
            assert!(n.y - n.h / 2.0 >= -0.5 && n.y + n.h / 2.0 <= laid.bounds.h + 0.5);
        }

        // Competing heads share a rank (equal y); no node sits above them.
        let head_ys: Vec<f64> = laid
            .nodes
            .iter()
            .filter(|n| n.is_head)
            .map(|n| n.y)
            .collect();
        assert!((head_ys[0] - head_ys[1]).abs() < 1.0, "heads share a rank");
        let min_head_y = head_ys.iter().cloned().fold(f64::INFINITY, f64::min);
        for n in &laid.nodes {
            if !n.is_head {
                assert!(n.y >= min_head_y, "no non-head node above a head");
            }
        }
    }

    #[test]
    fn layout_core_lays_out_tagged_edges_over_opaque_ids() {
        // A fact-shaped fork: node "a1" (replaced), replaced by two current heads "a2", "a3".
        let nodes = vec![
            SupersessionLayoutNode {
                id: "a1".into(),
                label: "a1".into(),
                is_head: false,
                is_superseded: true,
            },
            SupersessionLayoutNode {
                id: "a2".into(),
                label: "a2".into(),
                is_head: true,
                is_superseded: false,
            },
            SupersessionLayoutNode {
                id: "a3".into(),
                label: "a3".into(),
                is_head: true,
                is_superseded: false,
            },
        ];
        let edges = vec![
            SupersessionLayoutEdge {
                from: "a2".into(),
                to: "a1".into(),
                kind: Some("replaces"),
            },
            SupersessionLayoutEdge {
                from: "a3".into(),
                to: "a1".into(),
                kind: Some("replaces"),
            },
        ];

        let laid = layout_supersession_graph(&nodes, &edges).expect("layout");

        // Topology, never pixels.
        assert_eq!(laid.nodes.len(), 3);
        assert_eq!(laid.edges.len(), 2);
        for e in &laid.edges {
            assert_eq!(e.to, "a1");
            assert_ne!(e.from, "a1");
            assert_eq!(
                e.kind,
                Some("replaces"),
                "the edge kind rides through the layout"
            );
            assert!(e.path.len() >= 2);
        }
        let heads: Vec<&str> = laid
            .nodes
            .iter()
            .filter(|n| n.is_head)
            .map(|n| n.id.as_str())
            .collect();
        assert_eq!(heads.len(), 2);
        assert!(laid.bounds.w > 0.0 && laid.bounds.h > 0.0);
    }

    #[test]
    fn graph_display_labels_bound_unfamiliar_opaque_namespaces() {
        assert_eq!(
            short_graph_ref("obs_v2:sha256:abcdef0123456789"),
            "obs_v2:abcdef01"
        );
        assert_eq!(
            change_revision_graph_node_label("revision_v2:sha256:abcdef0123456789", true, false,),
            "current · context · revision_v2:abcdef01"
        );
        let label = fact_graph_node_label(
            "a_very_long_imported_fact_family_that_must_be_bounded",
            "an_extremely_long_imported_namespace:opaque:identifier-that-keeps-going",
        );
        assert!(label.chars().count() <= 32 + 3 + 24 + 1 + 12);
        assert!(label.starts_with("a very long imported fact family"));
        assert!(label.contains("an_extremely_long_import:identifier-t"));

        let recognized_namespace = format!("{}:sha256:{}", "n".repeat(300), "a".repeat(64));
        let recognized_label = fact_graph_node_label("observation", &recognized_namespace);
        assert!(
            recognized_label.len() <= 256,
            "recognized opaque namespaces must fit the browser wire limit"
        );
        assert!(
            recognized_label.ends_with(":aaaaaaaa"),
            "the compact digest fragment must survive namespace bounding"
        );

        let multibyte_label = fact_graph_node_label(&"é".repeat(200), &"界".repeat(200));
        assert!(
            multibyte_label.len() <= 256,
            "multibyte labels must be bounded by UTF-8 bytes"
        );
        assert!(
            std::str::from_utf8(multibyte_label.as_bytes()).is_ok(),
            "byte bounding must retain valid UTF-8"
        );
    }

    #[test]
    fn revision_thread_edges_omit_the_kind_field_on_the_wire() {
        use pointbreak::session::SupersessionView;
        // A <- B (B supersedes A): the revision adapter must pass kind = None so the
        // /api/threads wire is byte-identical to before this field existed.
        let view = SupersessionView::from_edges([
            (RevisionId::new("A"), vec![]),
            (RevisionId::new("B"), vec![RevisionId::new("A")]),
        ]);
        let component: std::collections::BTreeSet<RevisionId> =
            ["A", "B"].into_iter().map(RevisionId::new).collect();

        let laid = thread_layout(&component, &view).expect("layout");
        let json = serde_json::to_value(&laid.edges[0]).expect("serialize edge");

        assert!(
            json.get("kind").is_none(),
            "revision edge must omit `kind`: {json}"
        );
        assert_eq!(laid.edges[0].from, "B");
        assert_eq!(laid.edges[0].to, "A");
    }

    #[test]
    fn thread_layout_degenerate_single_node_has_no_edges() {
        use pointbreak::session::SupersessionView;
        let view = SupersessionView::from_edges([(RevisionId::new("solo"), vec![])]);
        let component: std::collections::BTreeSet<RevisionId> =
            std::iter::once(RevisionId::new("solo")).collect();

        let laid = thread_layout(&component, &view).expect("layout");
        assert_eq!(laid.nodes.len(), 1);
        assert_eq!(laid.edges.len(), 0);
        assert!(laid.nodes[0].is_head);
    }

    fn working_tree(root: &str) -> ReviewEndpoint {
        ReviewEndpoint::GitWorkingTree {
            worktree_root: root.to_owned(),
        }
    }

    fn commit(oid: &str) -> ReviewEndpoint {
        ReviewEndpoint::GitCommit {
            commit_oid: oid.to_owned(),
            tree_oid: "tree-oid".to_owned(),
        }
    }

    fn tree(oid: &str) -> ReviewEndpoint {
        ReviewEndpoint::GitTree {
            tree_oid: oid.to_owned(),
        }
    }

    fn index_tree(oid: &str) -> ReviewEndpoint {
        ReviewEndpoint::GitIndex {
            tree_oid: oid.to_owned(),
        }
    }

    fn captured_repo() -> (tempfile::TempDir, String, String) {
        let root = tempfile::tempdir().expect("create temp repo");
        let path = root.path();
        git(path, &["init"]);
        git(path, &["config", "user.name", "Shore Tests"]);
        git(path, &["config", "user.email", "shore-tests@example.com"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("src.txt"), "base\n").unwrap();
        git(path, &["add", "--all"]);
        git(path, &["commit", "-m", "base"]);
        std::fs::write(path.join("src.txt"), "changed\n").unwrap();
        let result = pointbreak::session::capture_worktree_review(
            pointbreak::session::CaptureOptions::new(path),
        )
        .expect("capture worktree review");
        (
            root,
            result.object_id.as_str().to_owned(),
            result.object_artifact_content_hash,
        )
    }

    fn append_provenance_free_revision(
        repo: &Path,
        object_id: &str,
        object_artifact_content_hash: &str,
    ) -> RevisionId {
        let revision_id = RevisionId::new(format!("rev:sha256:{}", "17".repeat(32)));
        let target = TargetRef::Review(ReviewTargetRef::Revision {
            revision_id: revision_id.clone(),
        });
        let idempotency_key = format!("fixture:provenance-free:{}", revision_id.as_str());
        let event = ShoreEvent::new(
            EventType::WorkObjectProposed,
            &idempotency_key,
            EventTarget::for_generative_move(
                JournalId::new("journal:default"),
                EngagementType::Review,
                target,
                None,
            )
            .unwrap(),
            Writer::shore_local("test"),
            WorkObjectProposedPayload {
                engagement_id: EngagementId::new(format!("engagement:sha256:{}", "18".repeat(32))),
                work_object: WorkObjectProposal::Revision {
                    revision: Revision {
                        id: revision_id.clone(),
                        object_id: ObjectId::new(object_id),
                        git_provenance: None,
                    },
                    summary: Some("generated revision".to_owned()),
                    object_artifact_content_hash: object_artifact_content_hash.to_owned(),
                    supersedes: Vec::new(),
                },
            },
            "2026-07-24T00:00:00Z",
        )
        .unwrap();
        let events_dir = common_dir_store(repo).join("events");
        let stem = Sha256::digest(idempotency_key.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        std::fs::write(
            events_dir.join(format!("{stem}.json")),
            serde_json::to_vec(&event).unwrap(),
        )
        .unwrap();
        revision_id
    }

    fn git(cwd: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap_or_else(|error| panic!("run git {args:?}: {error}"));
        assert!(
            output.status.success(),
            "git {args:?} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Capture a worktree review of a single file changed from `base` to `changed`,
    /// returning the captured object id and content hash.
    fn captured_repo_with(
        file: &str,
        base: &str,
        changed: &str,
    ) -> (tempfile::TempDir, String, String) {
        let root = tempfile::tempdir().expect("create temp repo");
        let path = root.path();
        git(path, &["init"]);
        git(path, &["config", "user.name", "Shore Tests"]);
        git(path, &["config", "user.email", "shore-tests@example.com"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        if let Some(parent) = Path::new(file).parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(path.join(parent)).unwrap();
        }
        std::fs::write(path.join(file), base).unwrap();
        git(path, &["add", "--all"]);
        git(path, &["commit", "-m", "base"]);
        std::fs::write(path.join(file), changed).unwrap();
        let result = pointbreak::session::capture_worktree_review(
            pointbreak::session::CaptureOptions::new(path),
        )
        .expect("capture worktree review");
        (
            root,
            result.object_id.as_str().to_owned(),
            result.object_artifact_content_hash,
        )
    }

    /// A repo whose store holds a forked supersession component: one root
    /// revision superseded by two competing head revisions. Returns the repo and
    /// the (root, head_b, head_c) revision ids.
    fn captured_fork_repo() -> (tempfile::TempDir, String, String, String) {
        let dir = tempfile::tempdir().expect("create temp repo");
        let path = dir.path();
        git(path, &["init"]);
        git(path, &["config", "user.name", "Shore Tests"]);
        git(path, &["config", "user.email", "shore-tests@example.com"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("src.txt"), "base\n").unwrap();
        git(path, &["add", "--all"]);
        git(path, &["commit", "-m", "base"]);

        std::fs::write(path.join("src.txt"), "root change\n").unwrap();
        let root = pointbreak::session::capture_worktree_review(
            pointbreak::session::CaptureOptions::new(path),
        )
        .expect("capture root revision");
        std::fs::write(path.join("src.txt"), "head b change\n").unwrap();
        let head_b = pointbreak::session::capture_worktree_review(
            pointbreak::session::CaptureOptions::new(path)
                .with_supersedes(vec![root.revision_id.clone()]),
        )
        .expect("capture first competing head");
        std::fs::write(path.join("src.txt"), "head c change\n").unwrap();
        let head_c = pointbreak::session::capture_worktree_review(
            pointbreak::session::CaptureOptions::new(path)
                .with_supersedes(vec![root.revision_id.clone()]),
        )
        .expect("capture second competing head");
        (
            dir,
            root.revision_id.as_str().to_owned(),
            head_b.revision_id.as_str().to_owned(),
            head_c.revision_id.as_str().to_owned(),
        )
    }

    /// The shared common-dir store a clone resolves by default
    /// (`<git-common-dir>/pointbreak`). A non-ephemeral worktree reads and writes here,
    /// so a post-capture store path resolves here, not the worktree-local
    /// `.pointbreak/data`.
    fn common_dir_store(repo: &Path) -> std::path::PathBuf {
        let output = std::process::Command::new("git")
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .current_dir(repo)
            .output()
            .expect("run git rev-parse --git-common-dir");
        assert!(output.status.success(), "git rev-parse --git-common-dir");
        let common_dir = String::from_utf8(output.stdout)
            .expect("git-common-dir is utf-8")
            .trim()
            .to_owned();
        Path::new(&common_dir).join("pointbreak")
    }

    fn stored_object_artifact_path(repo: &Path) -> std::path::PathBuf {
        let snapshots_dir = common_dir_store(repo).join("artifacts/objects");
        let mut entries: Vec<_> = std::fs::read_dir(&snapshots_dir)
            .expect("object artifacts dir exists")
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1, "exactly one stored object artifact");
        entries.remove(0)
    }

    fn stored_object_artifact_path_for_hash(repo: &Path, content_hash: &str) -> std::path::PathBuf {
        let filename = content_hash
            .strip_prefix("sha256:")
            .expect("capture artifact has a sha256 content hash");
        common_dir_store(repo)
            .join("artifacts/objects")
            .join(format!("{filename}.json"))
    }

    #[test]
    fn threads_json_advertises_domain_named_schema() {
        let (repo, _, _) = captured_repo();
        // The threads payload advertises its domain-named schema tag, not the
        // substrate "objects" term.
        let payload: serde_json::Value =
            serde_json::from_str(&threads_json(repo.path()).unwrap()).unwrap();
        assert_eq!(payload["schema"], "pointbreak.inspect-threads");
    }

    #[test]
    fn derived_thread_and_attention_documents_use_the_shared_projection_stamp() {
        let threads: serde_json::Value = serde_json::from_str(
            &serialize_derived_threads_payload(DerivedThreads {
                projection_stamp: "projection:shared".to_owned(),
                event_count: 7,
                supersession: SupersessionView::default(),
                diagnostics: Vec::new(),
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(threads["projectionStamp"], "projection:shared");
        assert!(threads.get("eventSetHash").is_none());

        let attention: serde_json::Value = serde_json::from_str(
            &serialize_derived_attention_payload(DerivedAttention {
                projection_stamp: "projection:shared".to_owned(),
                event_count: 7,
                items: Vec::new(),
                diagnostics: Vec::new(),
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(attention["projectionStamp"], "projection:shared");
        assert!(attention.get("eventSetHash").is_none());
    }

    #[test]
    fn attention_json_scopes_items_to_a_revision() {
        // Two independent revisions, one open (operative) input request each.
        let root = tempfile::tempdir().expect("create temp repo");
        let path = root.path();
        git(path, &["init"]);
        git(path, &["config", "user.name", "Shore Tests"]);
        git(path, &["config", "user.email", "shore-tests@example.com"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("src.txt"), "base\n").unwrap();
        git(path, &["add", "--all"]);
        git(path, &["commit", "-m", "base"]);
        std::fs::write(path.join("src.txt"), "change a\n").unwrap();
        let rev_a = pointbreak::session::capture_worktree_review(
            pointbreak::session::CaptureOptions::new(path),
        )
        .expect("capture revision a")
        .revision_id;
        std::fs::write(path.join("src.txt"), "change b\n").unwrap();
        let rev_b = pointbreak::session::capture_worktree_review(
            pointbreak::session::CaptureOptions::new(path),
        )
        .expect("capture revision b")
        .revision_id;
        assert_ne!(rev_a, rev_b);
        for revision in [&rev_a, &rev_b] {
            pointbreak::session::open_input_request(
                pointbreak::session::InputRequestOpenOptions::new(path)
                    .with_revision_id(revision.clone())
                    .with_track("agent:tests")
                    .with_title(format!("decide for {}", revision.as_str()))
                    .with_reason_code(
                        pointbreak::session::event::InputRequestReasonCode::ManualDecisionRequired,
                    ),
            )
            .expect("open input request");
        }

        let scoped: serde_json::Value =
            serde_json::from_str(&attention_json(path, Some(rev_a.as_str())).unwrap()).unwrap();
        let scoped_items = scoped["items"].as_array().unwrap();
        assert!(!scoped_items.is_empty(), "revision a's ask is in scope");
        for item in scoped_items {
            assert_eq!(item["revisionId"], serde_json::json!(rev_a.as_str()));
        }

        // The unscoped read is untouched by the new parameter: a superset that
        // still carries the other revision's item.
        let unscoped: serde_json::Value =
            serde_json::from_str(&attention_json(path, None).unwrap()).unwrap();
        let unscoped_items = unscoped["items"].as_array().unwrap();
        for item in scoped_items {
            assert!(unscoped_items.contains(item), "unscoped is a superset");
        }
        assert!(
            unscoped_items
                .iter()
                .any(|item| item["revisionId"] == serde_json::json!(rev_b.as_str())),
            "unscoped still surfaces revision b's ask"
        );
    }

    #[test]
    fn attention_json_scoped_to_a_fork_member_includes_competing_heads() {
        let (repo, _root_id, head_b, head_c) = captured_fork_repo();

        let scoped: serde_json::Value =
            serde_json::from_str(&attention_json(repo.path(), Some(&head_b)).unwrap()).unwrap();
        let items = scoped["items"].as_array().unwrap();

        // competing_heads anchors to the thread (no revisionId); the scoped read
        // returns it through component coverage — the case a client-side
        // revisionId filter cannot honestly reproduce.
        let competing = items
            .iter()
            .find(|item| item["kind"] == "competing_heads")
            .expect("scoped fork member surfaces the competing_heads item");
        assert!(competing.get("revisionId").is_none());
        let heads: Vec<&str> = competing["headRevisionIds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|head| head.as_str().unwrap())
            .collect();
        assert!(heads.contains(&head_b.as_str()) && heads.contains(&head_c.as_str()));
    }

    #[test]
    fn warm_history_cache_exercises_default_history_path() {
        let (repo, _, _) = captured_repo();
        let cache = super::super::cache::HistoryProjectionCache::new();

        warm_history_cache(repo.path(), &cache).expect("warm history cache");
        let payload: serde_json::Value = serde_json::from_str(
            &history_json(
                repo.path(),
                &cache,
                &HistoryQuery::default(),
                &HistoryPage::default(),
            )
            .expect("history json"),
        )
        .unwrap();

        assert_eq!(payload["schema"], "pointbreak.inspect-history");
        assert!(
            payload["entries"]
                .as_array()
                .is_some_and(|entries| !entries.is_empty()),
            "default warmed history path returns entries"
        );
    }

    #[test]
    fn default_limited_history_page_matches_warmed_cache() {
        let (repo, _, _) = captured_repo();
        let cache = super::super::cache::HistoryProjectionCache::new();
        let query = HistoryQuery {
            order: pointbreak::session::HistoryOrder::Desc,
            ..HistoryQuery::default()
        };
        let page = HistoryPage {
            limit: Some(2),
            ..HistoryPage::default()
        };

        let fast: serde_json::Value =
            serde_json::from_str(&history_json(repo.path(), &cache, &query, &page).unwrap())
                .unwrap();
        warm_history_cache(repo.path(), &cache).expect("warm history cache");
        let cached: serde_json::Value =
            serde_json::from_str(&history_json(repo.path(), &cache, &query, &page).unwrap())
                .unwrap();

        assert_eq!(fast, cached);
        assert_eq!(fast["offset"], 0);
        assert_eq!(fast["historyCount"], 2);
    }

    #[test]
    fn snapshot_json_serves_snapshot_scoped_wire() {
        let (repo, snapshot_id, _) = captured_repo();

        let wire: serde_json::Value =
            serde_json::from_str(&snapshot_json(repo.path(), &snapshot_id, None, None).unwrap())
                .unwrap();

        assert_eq!(wire["schema"], "pointbreak.review-snapshot");
        assert_eq!(wire["version"], 1);
        // Object-scoped wire: content hash + frozen diff only. Identity and
        // endpoints live on /api/revisions/{id} (from the projection), never here — so
        // the worktree root is simply absent (nothing to redact).
        assert!(wire["contentHash"].is_string());
        assert!(wire.get("revisionId").is_none());
        assert!(wire.get("source").is_none());
        assert!(wire.get("base").is_none());
        assert!(wire.get("target").is_none());
        assert!(wire.get("worktreeRootRedacted").is_none());
        assert!(wire.get("contentHashScope").is_none());
        assert!(wire.get("targetDisplay").is_none());
    }

    #[test]
    fn snapshot_json_includes_tokens_for_known_language() {
        let (repo, object_id, content_hash) = captured_repo_with(
            "src/lib.rs",
            "pub fn value() -> u32 { 1 }\n",
            "pub fn value() -> u32 { 2 }\n",
        );
        let json: serde_json::Value = serde_json::from_str(
            &snapshot_json(repo.path(), &object_id, Some(&content_hash), None).unwrap(),
        )
        .unwrap();
        let row = &json["snapshot"]["files"][0]["hunks"][0]["rows"][0];
        let tokens = row["tokens"]
            .as_array()
            .expect("highlighted row has tokens");
        assert!(!tokens.is_empty());
        assert!(
            tokens.iter().any(|t| t["kind"] == "keyword"),
            "a .rs row carries a keyword token"
        );
    }

    #[test]
    fn snapshot_json_is_byte_stable_across_two_calls() {
        let (repo, object_id, content_hash) = captured_repo_with(
            "src/lib.rs",
            "pub fn value() -> u32 { 1 }\n",
            "pub fn value() -> u32 { 2 }\n",
        );
        let cache = std::sync::RwLock::new(super::super::server::HighlightCache::new(8));
        let first =
            snapshot_json(repo.path(), &object_id, Some(&content_hash), Some(&cache)).unwrap();
        // The second call hits the content-hash cache and must return identical bytes.
        let second =
            snapshot_json(repo.path(), &object_id, Some(&content_hash), Some(&cache)).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn snapshot_body_includes_emphasis_and_is_cached() {
        // A single-word edit (`1` → `2`) on an otherwise-identical line: the shared content keeps the
        // width-ratio distance well under the guard, so the changed digit is emphasized.
        let (repo, object_id, content_hash) = captured_repo_with(
            "src/lib.rs",
            "pub fn value() -> u32 { 1 }\n",
            "pub fn value() -> u32 { 2 }\n",
        );
        let cache = std::sync::RwLock::new(super::super::server::HighlightCache::new(8));
        let first =
            snapshot_json(repo.path(), &object_id, Some(&content_hash), Some(&cache)).unwrap();
        assert!(
            first.contains("\"emphasis\""),
            "the rendered body carries intraline emphasis on the changed row"
        );
        // The second call hits the content-hash cache (unchanged key) and returns identical bytes,
        // so emphasis rides the existing cache with no key change or invalidation.
        let second =
            snapshot_json(repo.path(), &object_id, Some(&content_hash), Some(&cache)).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn snapshot_json_omits_tokens_for_unknown_language() {
        let (repo, object_id, content_hash) =
            captured_repo_with("notes.xyzzy", "alpha\n", "beta\n");
        let json: serde_json::Value = serde_json::from_str(
            &snapshot_json(repo.path(), &object_id, Some(&content_hash), None).unwrap(),
        )
        .unwrap();
        let row = &json["snapshot"]["files"][0]["hunks"][0]["rows"][0];
        // wire byte-identical to today for unhighlightable files: no `tokens` key.
        assert!(row.get("tokens").is_none());
    }

    #[test]
    fn snapshot_json_can_read_rebased_recapture_by_bound_hash() {
        let root = tempfile::tempdir().expect("create temp repo");
        let path = root.path();
        git(path, &["init"]);
        git(path, &["config", "user.name", "Shore Tests"]);
        git(path, &["config", "user.email", "shore-tests@example.com"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        std::fs::create_dir_all(path.join("src")).unwrap();
        let base = (1..=12)
            .map(|line| format!("preamble {line}\n"))
            .chain(["pub fn value() -> u32 { 1 }\n".to_owned()])
            .chain((1..=6).map(|line| format!("trailer {line}\n")))
            .collect::<String>();
        std::fs::write(path.join("src/lib.rs"), &base).unwrap();
        git(path, &["add", "--all"]);
        git(path, &["commit", "-m", "base"]);

        let reviewed = base.replace("pub fn value() -> u32 { 1 }", "pub fn value() -> u32 { 2 }");
        std::fs::write(path.join("src/lib.rs"), reviewed).unwrap();
        let first = pointbreak::session::capture_worktree_review(
            pointbreak::session::CaptureOptions::new(path),
        )
        .expect("capture first revision");

        git(path, &["checkout", "--", "src/lib.rs"]);
        let rebased_base = format!("inserted upstream line\n{base}");
        std::fs::write(path.join("src/lib.rs"), &rebased_base).unwrap();
        git(path, &["add", "--all"]);
        git(path, &["commit", "-m", "upstream insert"]);
        let rebased_reviewed =
            rebased_base.replace("pub fn value() -> u32 { 1 }", "pub fn value() -> u32 { 2 }");
        std::fs::write(path.join("src/lib.rs"), rebased_reviewed).unwrap();
        let second = pointbreak::session::capture_worktree_review(
            pointbreak::session::CaptureOptions::new(path)
                .with_supersedes(vec![first.revision_id.clone()]),
        )
        .expect("capture rebased successor");

        assert_eq!(first.object_id, second.object_id);
        assert_ne!(
            first.object_artifact_content_hash,
            second.object_artifact_content_hash
        );

        let first_wire: serde_json::Value = serde_json::from_str(
            &snapshot_json(
                path,
                first.object_id.as_str(),
                Some(&first.object_artifact_content_hash),
                None,
            )
            .unwrap(),
        )
        .unwrap();
        let second_wire: serde_json::Value = serde_json::from_str(
            &snapshot_json(
                path,
                second.object_id.as_str(),
                Some(&second.object_artifact_content_hash),
                None,
            )
            .unwrap(),
        )
        .unwrap();

        assert_eq!(
            first_wire["contentHash"],
            first.object_artifact_content_hash.as_str()
        );
        assert_eq!(
            second_wire["contentHash"],
            second.object_artifact_content_hash.as_str()
        );
    }

    #[test]
    fn snapshot_json_rejects_tampered_artifact_before_wire_shaping() {
        let (repo, snapshot_id, _) = captured_repo();
        let artifact_path = stored_object_artifact_path(repo.path());
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&artifact_path).unwrap()).unwrap();
        // Tamper a field that is inside the content hash for both v1 and v2 (the
        // snapshot rows). `DiffFile` is snake_case, unlike the camelCase wrapper.
        json["snapshot"]["files"][0]["new_path"] = serde_json::json!("/evil");
        std::fs::write(&artifact_path, serde_json::to_vec(&json).unwrap()).unwrap();

        let error = snapshot_json(repo.path(), &snapshot_id, None, None)
            .expect_err("tampered artifact is rejected before wire shaping");

        assert!(error.contains("snapshot not found or unreadable"));
        assert!(!error.contains("/evil"));
    }

    #[test]
    fn derives_basename_label_and_short_head_from_captured_fields() {
        let target = working_tree("/Users/x/worktrees/boardwalk/plan-0006");
        let base = commit("545b0eb81463aaaaaaaaaaaaaaaaaaaaaaaaaaaa");

        let display = derive_target_display(&target, &base, test_work_label());

        assert_eq!(display.kind, "working_tree");
        assert_eq!(display.label, "plan-0006");
        let head = display
            .head
            .as_ref()
            .expect("head derived from base commit");
        assert_eq!(head.commit_oid_short, "545b0eb");
        assert_eq!(head.label, "545b0eb");
        assert!(head.live_branch.is_none());
        assert!(display.path_private);
    }

    #[test]
    fn floors_empty_or_root_worktree_root_to_working_tree() {
        assert_eq!(
            derive_target_display(&working_tree("/"), &commit("abc1234"), test_work_label()).label,
            "working tree"
        );
        assert_eq!(
            derive_target_display(&working_tree(""), &commit("abc1234"), test_work_label()).label,
            "working tree"
        );
    }

    #[test]
    fn empty_commit_oid_yields_no_head() {
        let display =
            derive_target_display(&working_tree("/repo/wt"), &commit(""), test_work_label());
        assert!(display.head.is_none());
    }

    #[test]
    fn commit_target_displays_short_target_oid_label() {
        let display = derive_target_display(
            &commit("9fceb02d0ae598e95dc970b74767f19372d61af8"),
            &commit("abc1234def"),
            test_work_label(),
        );

        assert_eq!(display.kind, "git_commit");
        assert_eq!(display.label, "9fceb02");
        assert_eq!(display.head.unwrap().commit_oid_short, "abc1234");
        assert!(display.path_private);
    }

    #[test]
    fn revision_source_target_display_handles_git_tree_base_without_head() {
        let display = derive_target_display(
            &commit("9fceb02d0ae598e95dc970b74767f19372d61af8"),
            &tree("empty-tree"),
            test_work_label(),
        );

        assert_eq!(display.kind, "git_commit");
        assert_eq!(display.label, "9fceb02");
        assert!(display.head.is_none());
        assert!(display.path_private);
    }

    #[test]
    fn revision_source_target_display_handles_git_index_explicitly() {
        let display = derive_target_display(
            &index_tree("abcdef123456"),
            &commit("base1234"),
            test_work_label(),
        );

        assert_eq!(display.kind, "git_index");
        assert_eq!(display.label, "abcdef1");
        assert_eq!(display.head.unwrap().commit_oid_short, "base123");
        assert!(display.path_private);
    }

    #[test]
    fn commit_target_with_empty_oid_floors_to_kind_label() {
        let display = derive_target_display(&commit(""), &commit("abc1234def"), test_work_label());

        assert_eq!(display.kind, "git_commit");
        assert_eq!(display.label, "git commit");
        assert_ne!(display.label, "working tree");
    }

    #[test]
    fn serialized_block_is_camel_case_and_path_private() {
        let display = derive_target_display(
            &working_tree("/Users/x/worktrees/boardwalk/plan-0006"),
            &commit("545b0eb81463aaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            test_work_label(),
        );
        let json = serde_json::to_string(&display).unwrap();

        assert!(json.contains("\"pathPrivate\":true"));
        assert!(json.contains("\"commitOidShort\":\"545b0eb\""));
        assert!(json.contains("\"label\":\"plan-0006\""));
        // No raw absolute path and no worktreeRoot key leak into the display block.
        assert!(!json.contains("/Users"));
        assert!(!json.contains("worktreeRoot"));
    }

    fn entry(worktree: &str, commit: &str) -> RevisionListEntry {
        RevisionListEntry {
            captured_at: "2026-05-13T10:00:00Z".to_owned(),
            revision_id: RevisionId::new("rev:sha256:abc"),
            summary: None,
            object_id: ObjectId::new("snap:sha256:abc"),
            git_provenance: Some(GitProvenance {
                source: RevisionSource::GitWorktree {
                    mode: WorktreeCaptureMode::CombinedHeadToWorkingTree,
                    include_untracked: true,
                    pathspecs: Vec::new(),
                },
                base: ReviewEndpoint::GitCommit {
                    commit_oid: commit.to_owned(),
                    tree_oid: "tree-oid".to_owned(),
                },
                target: ReviewEndpoint::GitWorkingTree {
                    worktree_root: worktree.to_owned(),
                },
            }),
            object_artifact_content_hash: "sha256:artifact:abc".to_owned(),
            commit_range: pointbreak::session::RevisionCommitRangeView {
                revision_id: RevisionId::new("review-unit:sha256:abc"),
                anchored: false,
                current_commits: Vec::new(),
                current_refs: Vec::new(),
                withdrawn_commits: Vec::new(),
                withdrawn_refs: Vec::new(),
                diagnostics: Vec::new(),
            },
            merge_status: "unknown".to_owned(),
            grouped_revision_ids: vec![RevisionId::new("review-unit:sha256:abc")],
            merge_status_view: None,
        }
    }

    fn overview() -> RevisionOverviewDocument {
        RevisionOverviewDocument {
            current_assessment: RevisionOverviewAssessmentDocument {
                status: "resolved",
                assessment: Some(ReviewAssessment::Accepted),
            },
            attention: RevisionAttentionDocument {
                unassessed: false,
                accepted_with_follow_up: false,
                open_input_request_count: 0,
                responded_input_request_count: 0,
                failed_validation_count: 0,
                errored_validation_count: 0,
                stale_fact_count: 0,
            },
            validation_continuity: ValidationContinuitySummary::default(),
            counts: RevisionOverviewCounts {
                files: 1,
                rows: 1,
                observations: 0,
                input_requests: 0,
                assessments: 1,
                validation_checks: 0,
            },
            latest_activity: None,
            tracks: Vec::new(),
            actors: Vec::new(),
            tags: Vec::new(),
        }
    }

    #[test]
    fn units_document_splices_target_display_additively() {
        let mut summary_entry = entry(
            "/Users/x/worktrees/boardwalk/plan-0006",
            "545b0eb81463aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        );
        summary_entry.summary = Some("Make revision discovery readable".to_owned());
        let entries = vec![summary_entry];
        let overviews = BTreeMap::from([(
            "rev:sha256:abc".to_owned(),
            RevisionEntryOverviewDocument {
                overview: overview(),
                diagnostics: Vec::new(),
            },
        )]);

        let docs = to_unit_entry_documents(entries, overviews, &BTreeMap::new()).unwrap();
        let json = serde_json::to_value(&docs[0]).unwrap();

        // The derived, path-private targetDisplay is spliced in...
        assert_eq!(json["targetDisplay"]["label"], "plan-0006");
        assert_eq!(json["targetDisplay"]["head"]["commitOidShort"], "545b0eb");
        assert_eq!(json["targetDisplay"]["pathPrivate"], true);

        // ...and every prior field is still byte-present and unchanged (additive).
        assert_eq!(
            json["target"]["worktreeRoot"],
            "/Users/x/worktrees/boardwalk/plan-0006"
        );
        assert_eq!(json["target"]["kind"], "git_working_tree");
        assert_eq!(
            json["base"]["commitOid"],
            "545b0eb81463aaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        assert!(json["source"].is_object());
        assert_eq!(json["snapshotContentHash"], "sha256:artifact:abc");
        assert!(
            json.get("reviewUnitId").is_none(),
            "the redundant reviewUnitId alias is dropped"
        );
        assert_eq!(json["capturedAt"], "2026-05-13T10:00:00Z");
        assert_eq!(json["revisionId"], "rev:sha256:abc");
        assert_eq!(json["summary"], "Make revision discovery readable");
        assert_eq!(json["snapshotId"], "snap:sha256:abc");
        assert!(
            json.get("objectId").is_none() && json.get("objectArtifactContentHash").is_none(),
            "the inspector entry re-keys the shared fields into snapshot vocabulary"
        );
    }

    #[test]
    fn units_document_represents_provenance_free_revision_without_git_fields() {
        let mut non_git = entry("/ignored", "ignored");
        non_git.git_provenance = None;
        let entries = vec![non_git];
        let overviews = BTreeMap::from([(
            "rev:sha256:abc".to_owned(),
            RevisionEntryOverviewDocument {
                overview: overview(),
                diagnostics: Vec::new(),
            },
        )]);

        let docs = to_unit_entry_documents(entries, overviews, &BTreeMap::new()).unwrap();
        let json = serde_json::to_value(&docs[0]).unwrap();

        assert!(json.get("source").is_none());
        assert!(json.get("base").is_none());
        assert!(json.get("target").is_none());
        assert_eq!(json["targetDisplay"]["kind"], "non_git");
        assert_eq!(json["targetDisplay"]["label"], "non-git revision");
        assert_eq!(
            json["targetDisplay"]["workLabel"]["text"],
            "non-git revision"
        );
        assert!(json["targetDisplay"].get("head").is_none());
        assert_eq!(json["targetDisplay"]["pathPrivate"], true);
    }

    #[test]
    fn revision_detail_represents_provenance_free_revision_end_to_end() {
        let (repo, object_id, content_hash) = captured_repo();
        let revision_id = append_provenance_free_revision(repo.path(), &object_id, &content_hash);

        let json: serde_json::Value =
            serde_json::from_str(&revision_json(repo.path(), revision_id.as_str()).unwrap())
                .unwrap();
        let revision = &json["revision"];

        assert_eq!(revision["id"], revision_id.as_str());
        assert!(revision.get("source").is_none());
        assert!(revision.get("base").is_none());
        assert!(revision.get("target").is_none());
        assert_eq!(revision["targetDisplay"]["kind"], "non_git");
        assert_eq!(revision["targetDisplay"]["label"], NON_GIT_REVISION_FLOOR);
    }

    #[test]
    fn splice_target_display_adds_block_without_dropping_target_fields() {
        // Mirrors the /api/revision document shape: revision carries the verbatim target.
        let mut document = serde_json::json!({
            "revision": {
                "id": "review-unit:sha256:abc",
                "target": {
                    "kind": "git_working_tree",
                    "worktreeRoot": "/Users/x/worktrees/boardwalk/plan-0006"
                },
                "base": { "kind": "git_commit", "commitOid": "545b0eb81463", "treeOid": "t" }
            }
        });
        let display = derive_target_display(
            &working_tree("/Users/x/worktrees/boardwalk/plan-0006"),
            &commit("545b0eb81463aaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            test_work_label(),
        );

        splice_target_display(&mut document, display).unwrap();

        assert_eq!(document["revision"]["targetDisplay"]["label"], "plan-0006");
        assert_eq!(
            document["revision"]["targetDisplay"]["head"]["commitOidShort"],
            "545b0eb"
        );
        // Additive: the raw target endpoint is untouched.
        assert_eq!(
            document["revision"]["target"]["worktreeRoot"],
            "/Users/x/worktrees/boardwalk/plan-0006"
        );
        assert_eq!(document["revision"]["target"]["kind"], "git_working_tree");
    }

    #[test]
    fn legacy_worktree_root_payload_derives_basename_without_touching_identity() {
        // A payload that only ever carried `worktreeRoot`. Deriving the display
        // must be a pure read: it must not rewrite the Revision identity and
        // must not leak the raw path into the derived block.
        let revision_id = RevisionId::new("rev:sha256:legacy");
        let payload = WorkObjectProposedPayload {
            engagement_id: EngagementId::new("engagement:sha256:legacy"),
            work_object: WorkObjectProposal::Revision {
                revision: Revision {
                    id: revision_id.clone(),
                    object_id: ObjectId::new("obj:sha256:legacy"),
                    git_provenance: Some(GitProvenance {
                        source: RevisionSource::GitWorktree {
                            mode: WorktreeCaptureMode::CombinedHeadToWorkingTree,
                            include_untracked: true,
                            pathspecs: Vec::new(),
                        },
                        base: ReviewEndpoint::GitCommit {
                            commit_oid: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                            tree_oid: "tree-oid".to_owned(),
                        },
                        target: ReviewEndpoint::GitWorkingTree {
                            worktree_root: "/repo/legacy-wt".to_owned(),
                        },
                    }),
                },
                summary: None,
                object_artifact_content_hash: "sha256:artifact:legacy".to_owned(),
                supersedes: vec![],
            },
        };

        let WorkObjectProposal::Revision { revision, .. } = payload.work_object else {
            unreachable!("constructed a revision proposal");
        };
        let provenance = revision.git_provenance.as_ref().unwrap();
        let display =
            derive_target_display(&provenance.target, &provenance.base, test_work_label());
        let json = serde_json::to_string(&display).unwrap();

        assert_eq!(display.label, "legacy-wt");
        assert!(display.path_private);
        assert_eq!(display.head.as_ref().unwrap().commit_oid_short, "0123456");
        // No raw path leaks into the derived block.
        assert!(!json.contains("/repo"));
        // Derivation never rewrote identity (no event/file written).
        assert_eq!(revision.id, revision_id);
    }

    fn captured_commit_range_repo() -> (tempfile::TempDir, String, String) {
        let root = tempfile::tempdir().expect("create temp repo");
        let path = root.path();
        git(path, &["init"]);
        git(path, &["config", "user.name", "Shore Tests"]);
        git(path, &["config", "user.email", "shore-tests@example.com"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("src.txt"), "base\n").unwrap();
        git(path, &["add", "--all"]);
        git(path, &["commit", "-m", "base"]);
        std::fs::write(path.join("src.txt"), "next\n").unwrap();
        git(path, &["add", "--all"]);
        git(path, &["commit", "-m", "next"]);

        let result = pointbreak::session::capture_review(
            pointbreak::session::CaptureOptions::new(path).with_commit_range(
                pointbreak::session::CommitRangeSpec::new("HEAD~1").with_target_rev("HEAD"),
            ),
        )
        .expect("capture commit range review");
        let branch = current_branch(path);
        (root, result.revision_id.as_str().to_owned(), branch)
    }

    fn current_branch(repo: &Path) -> String {
        let output = std::process::Command::new("git")
            .args(["symbolic-ref", "--short", "HEAD"])
            .current_dir(repo)
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn revisions_json_keeps_revision_after_capture_target_is_amended() {
        let (repo, revision_id, _branch) = captured_commit_range_repo();
        let path = repo.path();

        std::fs::write(path.join("src.txt"), "amended\n").unwrap();
        git(path, &["add", "--all"]);
        git(path, &["commit", "--amend", "--no-edit"]);

        let summaries = Arc::new(SnapshotSummaryCache::new());
        let value: serde_json::Value =
            serde_json::from_str(&revisions_json(path, &summaries).unwrap()).unwrap();

        assert_eq!(value["revisionCount"], 1);
        let entry = value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["revisionId"] == revision_id)
            .unwrap_or_else(|| panic!("amended capture target removed the revision: {value}"));
        assert_eq!(entry["mergeStatus"], "unreachable");
    }

    #[test]
    fn revisions_json_represents_provenance_free_revision_end_to_end() {
        let (repo, object_id, content_hash) = captured_repo();
        let revision_id = append_provenance_free_revision(repo.path(), &object_id, &content_hash);
        let summaries = Arc::new(SnapshotSummaryCache::new());

        let value: serde_json::Value =
            serde_json::from_str(&revisions_json(repo.path(), &summaries).unwrap()).unwrap();
        let entry = value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["revisionId"] == revision_id.as_str())
            .expect("provenance-free revision is listed through the batch overview path");

        assert!(entry.get("source").is_none());
        assert!(entry.get("base").is_none());
        assert!(entry.get("target").is_none());
        assert_eq!(entry["targetDisplay"]["kind"], "non_git");
        assert_eq!(entry["targetDisplay"]["label"], NON_GIT_REVISION_FLOOR);
    }

    #[test]
    fn revisions_json_isolates_an_unavailable_snapshot_to_its_revision() {
        let root = tempfile::tempdir().expect("create temp repo");
        let path = root.path();
        git(path, &["init"]);
        git(path, &["config", "user.name", "Shore Tests"]);
        git(path, &["config", "user.email", "shore-tests@example.com"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("src.txt"), "base\n").unwrap();
        git(path, &["add", "--all"]);
        git(path, &["commit", "-m", "base"]);

        std::fs::write(path.join("src.txt"), "first change\n").unwrap();
        let unavailable = pointbreak::session::capture_worktree_review(
            pointbreak::session::CaptureOptions::new(path),
        )
        .expect("capture revision whose artifact will become unavailable");
        std::fs::write(path.join("src.txt"), "second change\n").unwrap();
        let healthy = pointbreak::session::capture_worktree_review(
            pointbreak::session::CaptureOptions::new(path)
                .with_supersedes(vec![unavailable.revision_id.clone()]),
        )
        .expect("capture healthy successor revision");

        std::fs::remove_file(stored_object_artifact_path_for_hash(
            path,
            &unavailable.object_artifact_content_hash,
        ))
        .expect("remove one bound snapshot artifact");

        let summaries = Arc::new(SnapshotSummaryCache::new());
        let value: serde_json::Value =
            serde_json::from_str(&revisions_json(path, &summaries).unwrap()).unwrap();
        let entries = value["entries"].as_array().expect("revision entries");
        assert_eq!(value["revisionCount"], 2);
        assert_eq!(entries.len(), 2);

        let unavailable_entry = entries
            .iter()
            .find(|entry| entry["revisionId"] == unavailable.revision_id.as_str())
            .expect("the incomplete revision remains visible");
        assert_eq!(
            unavailable_entry["diagnostics"][0]["code"],
            "snapshot_content_unavailable"
        );
        assert_eq!(unavailable_entry["overview"]["counts"]["files"], 0);
        assert!(
            unavailable_entry["diagnostics"][0]["message"]
                .as_str()
                .is_some_and(|message| message.contains(&unavailable.object_artifact_content_hash))
        );

        let healthy_entry = entries
            .iter()
            .find(|entry| entry["revisionId"] == healthy.revision_id.as_str())
            .expect("the healthy revision remains available");
        assert_eq!(healthy_entry["diagnostics"], serde_json::json!([]));
        assert!(healthy_entry["overview"]["counts"]["files"].as_u64() > Some(0));

        let detail: serde_json::Value = serde_json::from_str(
            &revision_json(path, unavailable.revision_id.as_str())
                .expect("the incomplete revision detail remains readable"),
        )
        .unwrap();
        assert_eq!(detail["revision"]["id"], unavailable.revision_id.as_str());
        assert_eq!(detail["summary"]["fileCount"], 0);
        assert_eq!(
            detail["diagnostics"][0]["code"],
            "snapshot_content_unavailable"
        );
    }

    #[test]
    fn revision_json_populates_live_branch_for_anchored_commit_on_a_branch() {
        let (repo, revision_id, branch) = captured_commit_range_repo();

        let value: serde_json::Value =
            serde_json::from_str(&revision_json(repo.path(), &revision_id).unwrap()).unwrap();

        assert_eq!(
            value["revision"]["targetDisplay"]["head"]["liveBranch"],
            serde_json::json!(branch),
            "the anchored target commit is the branch tip → live on that branch"
        );
    }

    #[test]
    fn revision_json_omits_live_branch_for_floating_worktree_capture() {
        let root = tempfile::tempdir().expect("create temp repo");
        let path = root.path();
        git(path, &["init"]);
        git(path, &["config", "user.name", "Shore Tests"]);
        git(path, &["config", "user.email", "shore-tests@example.com"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("src.txt"), "base\n").unwrap();
        git(path, &["add", "--all"]);
        git(path, &["commit", "-m", "base"]);
        std::fs::write(path.join("src.txt"), "changed\n").unwrap();
        let capture = pointbreak::session::capture_worktree_review(
            pointbreak::session::CaptureOptions::new(path),
        )
        .expect("capture worktree review");

        let value: serde_json::Value =
            serde_json::from_str(&revision_json(path, capture.revision_id.as_str()).unwrap())
                .unwrap();

        assert!(
            value["revision"]["targetDisplay"]["head"]["liveBranch"].is_null(),
            "a floating worktree capture has no current commit → liveBranch omitted"
        );
    }

    #[test]
    fn revision_json_classifies_positively_missing_commit_objects() {
        let (repo, revision_id, _branch) = captured_commit_range_repo();

        // A second repo that serves the same store but whose object database does
        // not hold the captured commits (the linked-inspector case).
        let elsewhere = tempfile::tempdir().expect("create separate repo");
        git(elsewhere.path(), &["init"]);
        git(elsewhere.path(), &["config", "user.name", "Shore Tests"]);
        git(
            elsewhere.path(),
            &["config", "user.email", "shore-tests@example.com"],
        );
        git(elsewhere.path(), &["config", "commit.gpgsign", "false"]);
        copy_dir_all(
            &common_dir_store(repo.path()),
            &common_dir_store(elsewhere.path()),
        );

        let value: serde_json::Value =
            serde_json::from_str(&revision_json(elsewhere.path(), &revision_id).unwrap()).unwrap();

        assert_eq!(
            value["commitRange"]["liveness"]["perCommit"][0]["condition"],
            "missing"
        );
        assert!(
            value["commitRange"]["liveness"]["perCommit"][0]
                .get("reason")
                .is_none(),
            "missing is a first-class condition, not an orphan reason"
        );
    }

    #[test]
    fn repository_git_failure_omits_liveness_instead_of_manufacturing_state() {
        let unavailable = tempfile::tempdir().expect("create non-repository directory");
        let commit_range = RevisionCommitRangeView {
            revision_id: RevisionId::new("rev:sha256:unavailable"),
            anchored: true,
            current_commits: vec![pointbreak::session::CurrentCommitAssociation {
                commit_oid: "a".repeat(40),
                tree_oid: "b".repeat(40),
                commit_association_id: None,
                source: pointbreak::session::CommitEdgeSource::CaptureTarget,
            }],
            current_refs: Vec::new(),
            withdrawn_commits: Vec::new(),
            withdrawn_refs: Vec::new(),
            diagnostics: Vec::new(),
        };
        let mut document = serde_json::json!({
            "commitRange": {},
            "diagnostics": [],
            "revision": { "targetDisplay": { "head": {} } }
        });

        splice_repository_liveness(
            &mut document,
            &commit_range,
            unavailable.path(),
            Some("head"),
        )
        .unwrap();

        assert!(
            document["commitRange"].get("liveness").is_none(),
            "a Git command failure omits enrichment instead of manufacturing a condition"
        );
        assert!(
            document["revision"]["targetDisplay"]["head"]
                .get("liveBranch")
                .is_none()
        );
    }

    #[test]
    fn revision_json_resolves_a_grouped_away_revision_id() {
        // Two worktree captures anchored to one commit converge on a shared OID
        // and fold into a single representative list entry, while their revision
        // ids stay distinct (the identity fold is per-worktree).
        let root = tempfile::tempdir().expect("create temp repo");
        let path = root.path();
        git(path, &["init"]);
        git(path, &["config", "user.name", "Shore Tests"]);
        git(path, &["config", "user.email", "shore-tests@example.com"]);
        git(path, &["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("src.txt"), "base\n").unwrap();
        git(path, &["add", "--all"]);
        git(path, &["commit", "-m", "base"]);

        std::fs::write(path.join("src.txt"), "changed here\n").unwrap();
        let main_capture = pointbreak::session::capture_worktree_review(
            pointbreak::session::CaptureOptions::new(path),
        )
        .expect("capture main worktree revision");
        let main_revision = main_capture.revision_id.as_str().to_owned();
        pointbreak::session::associate_commit(
            pointbreak::session::AssociateCommitOptions::new(path, "HEAD")
                .with_track("agent:tests")
                .with_revision_id(main_capture.revision_id.clone()),
        )
        .expect("associate main revision with the landing commit");

        let sibling = tempfile::tempdir().expect("create sibling worktree dir");
        let sibling_path = sibling.path().join("wt");
        git(
            path,
            &[
                "worktree",
                "add",
                "--detach",
                sibling_path.to_str().unwrap(),
                "HEAD",
            ],
        );
        std::fs::write(sibling_path.join("src.txt"), "changed elsewhere\n").unwrap();
        let sibling_capture = pointbreak::session::capture_worktree_review(
            pointbreak::session::CaptureOptions::new(&sibling_path),
        )
        .expect("capture sibling worktree revision");
        let sibling_revision = sibling_capture.revision_id.as_str().to_owned();
        assert_ne!(main_revision, sibling_revision);
        pointbreak::session::associate_commit(
            pointbreak::session::AssociateCommitOptions::new(&sibling_path, "HEAD")
                .with_track("agent:tests")
                .with_revision_id(sibling_capture.revision_id.clone()),
        )
        .expect("associate sibling revision with the same commit");
        let repo = root;

        // The paged collection keys its cursor and count to captured revisions,
        // so shared-commit siblings remain separate rows with singleton member
        // sets instead of straddling an opaque page boundary.
        let summaries = Arc::new(SnapshotSummaryCache::new());
        let listed: serde_json::Value =
            serde_json::from_str(&revisions_json(repo.path(), &summaries).unwrap()).unwrap();
        let entries = listed["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2, "one page row per captured revision");
        assert!(entries.iter().all(|entry| {
            entry["groupedRevisionIds"]
                .as_array()
                .is_some_and(|ids| ids.len() == 1 && ids[0] == entry["revisionId"])
        }));

        // The composite endpoint remains entity-primary for either id.
        let doc: serde_json::Value =
            serde_json::from_str(&revision_json(repo.path(), &sibling_revision).unwrap()).unwrap();
        assert_eq!(doc["revision"]["id"], serde_json::json!(sibling_revision));
    }

    #[test]
    fn revision_json_carries_fork_gated_revision_supersession() {
        let (repo, root_id, head_b, head_c) = captured_fork_repo();

        // ADR-0021 D6: the block renders from component data identically under
        // EVERY member's document — never hosted under one head.
        let mut blocks = Vec::new();
        for member in [&root_id, &head_b, &head_c] {
            let doc: serde_json::Value =
                serde_json::from_str(&revision_json(repo.path(), member).unwrap()).unwrap();
            let sup = doc
                .get("revisionSupersession")
                .unwrap_or_else(|| panic!("fork-gated block present for {member}"));

            assert_eq!(sup["competing"], true);
            let heads: Vec<&str> = sup["heads"]
                .as_array()
                .unwrap()
                .iter()
                .map(|head| head.as_str().unwrap())
                .collect();
            assert_eq!(heads.len(), 2);
            assert!(heads.contains(&head_b.as_str()) && heads.contains(&head_c.as_str()));
            // Heads are id-ordered (BTreeSet iteration) — same bytes regardless
            // of which member's page requests them.
            assert!(heads.windows(2).all(|pair| pair[0] <= pair[1]));
            assert_eq!(
                sup["superseded"],
                serde_json::json!([root_id.as_str()]),
                "the root is the one superseded member"
            );
            assert_eq!(sup["revisions"].as_array().unwrap().len(), 3);
            assert!(sup["laidOut"]["nodes"].as_array().unwrap().len() >= 3);

            blocks.push(serde_json::to_string(sup).unwrap());
        }
        assert_eq!(blocks[0], blocks[1], "byte-equal under every member");
        assert_eq!(blocks[1], blocks[2], "byte-equal under every member");
    }

    #[test]
    fn revision_json_omits_revision_supersession_for_singleton_component() {
        let (repo, revision_id, _branch) = captured_commit_range_repo();

        let doc: serde_json::Value =
            serde_json::from_str(&revision_json(repo.path(), &revision_id).unwrap()).unwrap();

        // Fork-gated: a linear, never-recaptured revision's wire is byte-identical
        // to today — the key is absent, mirroring the factSupersession gating.
        assert!(doc.get("revisionSupersession").is_none());
    }

    fn copy_dir_all(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_dir_all(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }

    #[test]
    fn resolve_head_live_branch_prefers_head_then_falls_back_to_single_unambiguous() {
        use pointbreak::session::{CommitGraphCondition, CommitLiveness, LivenessEnrichment};

        // Head commit itself is among the current commits → use its own branch.
        let matched = LivenessEnrichment {
            per_commit: vec![CommitLiveness {
                commit_oid: "headoid".to_owned(),
                condition: CommitGraphCondition::Live,
                live_branch: Some("main".to_owned()),
                retention: None,
            }],
            headline: Some(CommitGraphCondition::Live),
            ref_continuity: Vec::new(),
            diagnostics: Vec::new(),
        };
        assert_eq!(
            resolve_head_live_branch(&matched, "headoid").as_deref(),
            Some("main")
        );

        // Head not among current commits (commit-range base != target) → fall back
        // to the unit's single live branch.
        assert_eq!(
            resolve_head_live_branch(&matched, "baseoid").as_deref(),
            Some("main")
        );

        // Two current commits on different branches → ambiguous → None.
        let ambiguous = LivenessEnrichment {
            per_commit: vec![
                CommitLiveness {
                    commit_oid: "a".to_owned(),
                    condition: CommitGraphCondition::Live,
                    live_branch: Some("main".to_owned()),
                    retention: None,
                },
                CommitLiveness {
                    commit_oid: "b".to_owned(),
                    condition: CommitGraphCondition::Live,
                    live_branch: Some("feature".to_owned()),
                    retention: None,
                },
            ],
            headline: None,
            ref_continuity: Vec::new(),
            diagnostics: Vec::new(),
        };
        assert_eq!(resolve_head_live_branch(&ambiguous, "baseoid"), None);
    }

    /// Trust-set equality is structural: enrollment changes compare unequal and
    /// unchanged documents compare equal for any projection cache key that owns
    /// reader-relative rendering.
    #[test]
    fn trust_set_equality_tracks_enrollment_changes_and_nothing_else() {
        let dir = tempfile::tempdir().expect("temp allowed-signers dir");
        let write = |name: &str, contents: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, contents).expect("write allowed-signers fixture");
            TrustSet::from_allowed_signers_file(&path).expect("parse allowed-signers fixture")
        };

        let empty = write("empty.json", r#"{"allowedSigners":{}}"#);
        let enrolled = write(
            "one.json",
            r#"{"allowedSigners":{"actor:agent:codex":["did:key:z6MkehRgf7yJbgaGfYsdoAsKdBPE3dj2CYhowQdcjqSJgvVd"]}}"#,
        );
        let enrolled_again = write(
            "one-again.json",
            r#"{"allowedSigners":{"actor:agent:codex":["did:key:z6MkehRgf7yJbgaGfYsdoAsKdBPE3dj2CYhowQdcjqSJgvVd"]}}"#,
        );

        assert_ne!(
            empty, enrolled,
            "an enrollment must miss the response cache"
        );
        assert_eq!(
            enrolled, enrolled_again,
            "an unchanged trust document must keep hitting the cache"
        );
    }

    #[test]
    fn history_cache_rebuilds_when_trust_configuration_changes() {
        let (repo, _, _) = captured_repo();
        let cache = super::super::cache::HistoryProjectionCache::new();

        let first = cached_history_base(repo.path(), &cache).expect("warm history cache");
        let unchanged = cached_history_base(repo.path(), &cache).expect("unchanged config");
        assert!(
            Arc::ptr_eq(&first, &unchanged),
            "an unchanged configuration keeps hitting the cache"
        );

        // Enrollment changes trust-dependent rendering without appending an
        // event — the head marker is untouched — so the cached base must be
        // rebuilt, not served stale (#460).
        std::fs::create_dir_all(repo.path().join(".pointbreak")).unwrap();
        std::fs::write(
            repo.path().join(".pointbreak/allowed-signers.json"),
            r#"{"allowedSigners":{"actor:git-email:alice@example.com":["did:key:z6MkehRgf7yJbgaGfYsdoAsKdBPE3dj2CYhowQdcjqSJgvVd"]}}"#,
        )
        .unwrap();
        let rebuilt = cached_history_base(repo.path(), &cache).expect("rebuild after enrollment");
        assert!(
            !Arc::ptr_eq(&first, &rebuilt),
            "a trust-configuration change must miss the history cache"
        );

        // Every discovered document keys the cache, not just the trust set:
        // a delegation edit must rebuild the same way.
        std::fs::write(
            repo.path().join(".pointbreak/delegates.json"),
            r#"{"delegates":{"actor:agent:claude-code":[{"principal":"actor:git-email:alice@example.com","validFrom":"2026-06-10T00:00:00Z","validUntil":null}]}}"#,
        )
        .unwrap();
        let redelegated =
            cached_history_base(repo.path(), &cache).expect("rebuild after delegation edit");
        assert!(
            !Arc::ptr_eq(&rebuilt, &redelegated),
            "a delegation change must miss the history cache"
        );
    }

    #[test]
    fn freshness_reports_commit_graph_stamp_movement() {
        let (repo, _, _) = captured_repo();

        let freshness = |repo: &Path| -> serde_json::Value {
            // The route hoists one stamp derivation per poll and feeds it to
            // the payload; mirror that wiring here.
            let stamp = freshness_commit_graph_stamp(repo);
            serde_json::from_str(&freshness_json(repo, stamp).unwrap()).unwrap()
        };
        let first = freshness(repo.path());
        assert!(
            first["commitGraphStamp"].is_string(),
            "freshness carries the commit-graph stamp: {first}"
        );

        // A pure-git ref move leaves the event count unchanged but moves the
        // stamp, so the polling client knows to refetch (#467).
        git(repo.path(), &["branch", "stamp-probe"]);
        let second = freshness(repo.path());
        assert_eq!(first["eventCount"], second["eventCount"]);
        assert_ne!(
            first["commitGraphStamp"], second["commitGraphStamp"],
            "a ref move must move the stamp"
        );
    }
}
