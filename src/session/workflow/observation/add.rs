use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::json;

use super::target::{
    CurrentRevisionContext, ObservationTargetSelector, RevisionScope, RevisionSelection,
    resolve_observation_target, resolve_revision_for_write,
};
use super::util::{required_title, staged_body, validated_track_id};
use crate::canonical_hash::{sha256_bytes_hex, sha256_json_prefixed};
use crate::crypto::EventSigner;
use crate::error::{Result, ShoreError};
use crate::model::{
    ActorId, EventId, ObservationId, ReviewTargetRef, RevisionId, TargetRef, TrackId, id_prefix,
};
use crate::session::acknowledgement::DerivedWriteAggregate;
use crate::session::event::{
    BodyContentType, EventTarget, EventType, ReviewObservationRecordedPayload, ShoreEvent,
    review_subject_id,
};
use crate::session::state::ProjectionDiagnostic;
use crate::session::store::content::ContentArtifacts;
use crate::session::store::resolution::{
    prepare_write_landing, resolve_change_write_store, resolve_write_store,
    resolve_write_validation_store,
};
use crate::session::store_init::RepositoryPaths;
use crate::session::workflow::util::sorted_unique;
use crate::session::{
    BestEffortSkipSink, EventSigningOptions, EventWriteOutcome, WriteAcknowledgementV1,
    current_timestamp, sign_event_if_requested, writer_from_options,
};
use crate::storage::LocalStorage;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObservationAddOptions {
    repo: PathBuf,
    revision_id: Option<RevisionId>,
    exact_revision_id: Option<RevisionId>,
    review_cursor: Option<String>,
    track: Option<String>,
    title: Option<String>,
    body: Option<String>,
    body_content_type: BodyContentType,
    target: ObservationTargetSelector,
    tags: Vec<String>,
    confidence: Option<String>,
    supersedes_observation_ids: Vec<ObservationId>,
    responds_to_observation_ids: Vec<ObservationId>,
    idempotency_key: Option<String>,
    actor_id: Option<ActorId>,
    signing: EventSigningOptions,
}

impl ObservationAddOptions {
    pub fn new(repo: impl AsRef<Path>) -> Self {
        Self {
            repo: repo.as_ref().to_path_buf(),
            revision_id: None,
            exact_revision_id: None,
            review_cursor: None,
            track: None,
            title: None,
            body: None,
            body_content_type: BodyContentType::TextPlain,
            target: ObservationTargetSelector::revision(),
            tags: Vec::new(),
            confidence: None,
            supersedes_observation_ids: Vec::new(),
            responds_to_observation_ids: Vec::new(),
            idempotency_key: None,
            actor_id: None,
            signing: EventSigningOptions::default(),
        }
    }

    /// Attribute the durable write to an explicit actor, overriding the
    /// `POINTBREAK_ACTOR_ID` env var and the local Git identity. A malformed id is
    /// ignored (falls back to env, then Git); `None` keeps the default
    /// resolution. The chosen actor is part of the observation's
    /// content-addressed identity.
    pub fn with_actor_id(mut self, actor_id: ActorId) -> Self {
        self.actor_id = Some(actor_id);
        self
    }

    pub fn with_revision_id(mut self, id: RevisionId) -> Self {
        self.revision_id = Some(id);
        self
    }

    pub fn with_exact_revision_id(mut self, id: RevisionId) -> Self {
        self.exact_revision_id = Some(id);
        self
    }
    pub fn with_review_cursor(mut self, cursor: impl Into<String>) -> Self {
        self.review_cursor = Some(cursor.into());
        self
    }
    pub fn with_track(mut self, track: impl Into<String>) -> Self {
        self.track = Some(track.into());
        self
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn with_body(mut self, body: impl Into<String>) -> Self {
        self.body = Some(body.into());
        self
    }

    pub fn with_body_content_type(mut self, content_type: BodyContentType) -> Self {
        self.body_content_type = content_type;
        self
    }

    pub fn with_target(mut self, target: ObservationTargetSelector) -> Self {
        self.target = target;
        self
    }

    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    pub fn with_confidence(mut self, confidence: impl Into<String>) -> Self {
        self.confidence = Some(confidence.into());
        self
    }

    pub fn superseding(mut self, observation_id: ObservationId) -> Self {
        self.supersedes_observation_ids.push(observation_id);
        self
    }

    pub fn responding_to(mut self, observation_id: ObservationId) -> Self {
        self.responds_to_observation_ids.push(observation_id);
        self
    }

    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    pub fn sign_with<S>(mut self, signer: S) -> Self
    where
        S: EventSigner + Send + Sync + 'static,
    {
        self.signing = EventSigningOptions::sign_with(signer);
        self
    }

    pub fn sign_with_best_effort<S>(mut self, signer: S, skip_sink: BestEffortSkipSink) -> Self
    where
        S: EventSigner + Send + Sync + 'static,
    {
        self.signing = EventSigningOptions::sign_with_best_effort(signer, skip_sink);
        self
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObservationAddResult {
    pub acknowledgement: WriteAcknowledgementV1,
    pub revision_id: RevisionId,
    pub observation_id: ObservationId,
    pub event_id: EventId,
    pub track_id: TrackId,
    pub target: ReviewTargetRef,
    pub tags: Vec<String>,
    pub body_content_hash: Option<String>,
    pub events_created: usize,
    pub events_existing: usize,
    pub events_created_by_type: BTreeMap<String, usize>,
    pub diagnostics: Vec<ProjectionDiagnostic>,
}

#[cfg(any(target_os = "macos", windows))]
mod owned;

pub fn record_observation(options: ObservationAddOptions) -> Result<ObservationAddResult> {
    #[cfg(any(target_os = "macos", windows))]
    if crate::session::append_progress::consumer::selected() {
        return owned::record(options);
    }
    // Validation/derivation reads resolve the writer-visible union (linked store
    // ∪ unsynced local events) so a fact attached in a linked checkout validates
    // against everything the writer can see. The write half below writes through
    // to that same store (the clone-local store in linked mode), so the fact is
    // visible to reads in place.
    let change_write = options.review_cursor.is_some();
    let events = if change_write {
        crate::session::change_reader_state_for_repo(&options.repo)?
            .ready()
            .ok_or_else(|| ShoreError::WorkflowInputInvalid {
                reason: "complete Change authority is unavailable".to_owned(),
            })?
            .events()
            .to_vec()
    } else {
        resolve_write_validation_store(&options.repo)?.validation_events()?
    };
    let worktree_root = RepositoryPaths::resolve(&options.repo)?
        .worktree_root()
        .to_path_buf();
    let cursor_revision = options
        .review_cursor
        .as_deref()
        .map(|cursor| super::super::exact_revision_from_review_cursor(&options.repo, cursor))
        .transpose()?;
    if cursor_revision.is_some()
        && (options.revision_id.is_some() || options.exact_revision_id.is_some())
    {
        return Err(ShoreError::WorkflowInputInvalid {
            reason: "--review-cursor cannot be combined with another Revision selector".to_owned(),
        });
    }
    let resolved = resolve_revision_for_write(
        &events,
        RevisionSelection::from_revision_options(
            options.revision_id.as_ref(),
            cursor_revision
                .as_ref()
                .or(options.exact_revision_id.as_ref()),
        )?,
        &CurrentRevisionContext::for_repo(&options.repo)?,
        RevisionScope::default(),
    )?;
    let target = resolve_observation_target(&worktree_root, &resolved, &options.target)?;
    let title = required_title(options.title.as_deref())?;
    let write_store = if change_write {
        resolve_change_write_store(&options.repo)?
    } else {
        resolve_write_store(&options.repo)?
    };
    let writer = writer_from_options(write_store.worktree_root(), options.actor_id.as_ref());
    let storage = LocalStorage::new(write_store.store_dir());
    let _authority = prepare_write_landing(&write_store, &storage)?;
    let event_store = write_store.event_store()?;
    let prepared =
        PreparedObservation::new(&options, title, target, &resolved.revision_id, &writer)?;
    if !event_store.event_exists(&prepared.key)?
        && let (Some(path), Some(bytes)) =
            (&prepared.payload.body_artifact_path, &prepared.body_bytes)
    {
        ContentArtifacts::from_backend(write_store.backend()).put_note_body(path, bytes)?;
    }
    let event = prepared.event(
        resolved.journal_id,
        writer,
        current_timestamp(),
        &options.signing,
    )?;
    let acknowledgement = if change_write {
        event_store.record_change_event_once_acknowledged(&event)?
    } else {
        event_store.record_event_once_acknowledged(&event)?
    };
    Ok(prepared.result(resolved.revision_id, event.event_id, acknowledgement))
}

struct PreparedObservation {
    key: String,
    track: TrackId,
    payload: ReviewObservationRecordedPayload,
    body_bytes: Option<Vec<u8>>,
}

impl PreparedObservation {
    fn new(
        input: &ObservationAddOptions,
        title: String,
        target: ReviewTargetRef,
        revision: &RevisionId,
        writer: &crate::session::event::Writer,
    ) -> Result<Self> {
        let track_id = validated_track_id(input.track.as_deref().ok_or_else(|| {
            ShoreError::WorkflowInputInvalid {
                reason: "track is required".to_owned(),
            }
        })?)?;
        let body_content_hash = input
            .body
            .as_ref()
            .map(|body| format!("sha256:{}", sha256_bytes_hex(body.as_bytes())));
        let body_content_type = if body_content_hash.is_some() {
            input.body_content_type
        } else {
            BodyContentType::TextPlain
        };
        let (body, body_artifact_path, body_artifact_bytes, body_byte_size) =
            staged_body(input.body.as_deref())?;
        // Normalize the fact-pointer lists once (sort *and* dedup) and feed the same
        // canonical lists to both the content id and the stored payload, so set-equal
        // or duplicate-bearing re-writes converge byte-identically (GH #324; ADR-0026
        // D2) instead of hard-conflicting on payload_hash.
        let supersedes_observation_ids = sorted_unique(input.supersedes_observation_ids.clone());
        let responds_to_observation_ids = sorted_unique(input.responds_to_observation_ids.clone());
        let observation_id = build_observation_id(ObservationIdMaterial {
            target: &target,
            track_id: &track_id,
            title: &title,
            body_content_hash: body_content_hash.as_deref(),
            body_content_type: body_content_type.identity_tag(),
            tags: &input.tags,
            confidence: input.confidence.as_deref(),
            supersedes_observation_ids: &supersedes_observation_ids,
            responds_to_observation_ids: &responds_to_observation_ids,
            writer_actor_id: writer.actor_id.as_str(),
        })?;
        let source_key = input
            .idempotency_key
            .as_deref()
            .unwrap_or_else(|| observation_id.as_str());
        let idempotency_key =
            ReviewObservationRecordedPayload::idempotency_key(revision, &track_id, source_key);

        Ok(Self {
            track: track_id,
            key: idempotency_key,
            body_bytes: body_artifact_bytes,
            payload: ReviewObservationRecordedPayload {
                observation_id,
                target,
                title,
                body,
                body_content_type,
                body_artifact_path,
                body_byte_size,
                body_content_hash,
                tags: input.tags.clone(),
                confidence: input.confidence.clone(),
                supersedes_observation_ids,
                responds_to_observation_ids,
            },
        })
    }

    fn event(
        &self,
        journal: crate::model::JournalId,
        writer: crate::session::event::Writer,
        occurred_at: String,
        signing: &EventSigningOptions,
    ) -> Result<ShoreEvent> {
        let mut event = ShoreEvent::new(
            EventType::ReviewObservationRecorded,
            self.key.clone(),
            EventTarget::for_subject(
                journal,
                TargetRef::Review(self.payload.target.clone()),
                Some(self.track.clone()),
            )?,
            writer,
            self.payload.clone(),
            occurred_at,
        )?;
        sign_event_if_requested(&mut event, signing)?;
        Ok(event)
    }

    fn result(
        self,
        revision_id: RevisionId,
        event_id: EventId,
        write: crate::session::acknowledgement::EventWriteAcknowledgement,
    ) -> ObservationAddResult {
        let mut events_created_by_type = BTreeMap::new();
        let mut derived = DerivedWriteAggregate::default();
        let outcome = derived.record(write);
        let (events_created, events_existing) = match outcome {
            EventWriteOutcome::Created => {
                events_created_by_type.insert("review_observation_recorded".to_owned(), 1);
                (1, 0)
            }
            EventWriteOutcome::Existing | EventWriteOutcome::ExistingDivergentSignature => (0, 1),
        };

        let mut diagnostics = Vec::new();
        let acknowledgement = derived.finish(events_created, events_existing, &mut diagnostics);

        ObservationAddResult {
            acknowledgement,
            revision_id,
            observation_id: self.payload.observation_id,
            event_id,
            track_id: self.track,
            target: self.payload.target,
            tags: self.payload.tags,
            body_content_hash: self.payload.body_content_hash,
            events_created,
            events_existing,
            events_created_by_type,
            diagnostics,
        }
    }
}

pub(crate) struct ObservationIdMaterial<'a> {
    pub(crate) track_id: &'a TrackId,
    pub(crate) target: &'a ReviewTargetRef,
    pub(crate) title: &'a str,
    pub(crate) body_content_hash: Option<&'a str>,
    pub(crate) body_content_type: Option<&'a str>,
    pub(crate) tags: &'a [String],
    pub(crate) confidence: Option<&'a str>,
    pub(crate) supersedes_observation_ids: &'a [ObservationId],
    pub(crate) responds_to_observation_ids: &'a [ObservationId],
    pub(crate) writer_actor_id: &'a str,
}

pub(crate) fn build_observation_id(material: ObservationIdMaterial<'_>) -> Result<ObservationId> {
    let mut tags = material.tags.to_vec();
    tags.sort();
    // Sort *and* dedup so a set-equal or duplicate-bearing fact-pointer list folds
    // to one id; the stored payload normalizes identically (GH #324).
    let mut supersedes = material
        .supersedes_observation_ids
        .iter()
        .map(|observation_id| observation_id.as_str())
        .collect::<Vec<_>>();
    supersedes.sort();
    supersedes.dedup();
    let mut responds_to = material
        .responds_to_observation_ids
        .iter()
        .map(|observation_id| observation_id.as_str())
        .collect::<Vec<_>>();
    responds_to.sort();
    responds_to.dedup();
    // Fold the opaque subject id (kind-tag-free), never the renamable structural
    // target, so a future rename of the target's kind tag is projection-only (DD1).
    let mut value = json!({
        "subjectId": review_subject_id(material.target)?,
        "trackId": material.track_id.as_str(),
        "title": material.title,
        "bodyContentHash": material.body_content_hash,
        "tags": tags,
        "confidence": material.confidence,
        "supersedesObservationIds": supersedes,
        "writerActorId": material.writer_actor_id,
    });
    if let Some(body_content_type) = material.body_content_type {
        value["bodyContentType"] = json!(body_content_type);
    }
    // Fold the response links only when present. An empty list must not add a key
    // to the id material, or every existing observation (none of which respond to
    // anything) would get a new id and break idempotency for already-stored events.
    if !responds_to.is_empty() {
        value["respondsToObservationIds"] = json!(responds_to);
    }
    let digest = sha256_json_prefixed(&value)?;
    Ok(ObservationId::new(format!(
        "{}:{digest}",
        id_prefix::OBSERVATION
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_material() -> (TrackId, ReviewTargetRef) {
        let track_id = TrackId::new("agent:codex");
        let target = ReviewTargetRef::Revision {
            revision_id: RevisionId::new("rev:sha256:fixed"),
        };
        (track_id, target)
    }

    /// The id a byte-identical observation with no response links produces. Pins
    /// the empty case: folding an empty response list must leave the id untouched
    /// (otherwise every already-stored observation would silently re-key).
    const EMPTY_RESPONSE_LINK_ID: &str =
        "obs:sha256:c9dab47033e41a95e1f4c020658bb336bc3139d9124fd667187d2df6a95bccad";

    #[test]
    fn empty_response_links_keep_the_historical_observation_id() {
        let (track_id, target) = synthetic_material();
        let id = build_observation_id(ObservationIdMaterial {
            track_id: &track_id,
            target: &target,
            title: "x",
            body_content_hash: None,
            body_content_type: None,
            tags: &[],
            confidence: None,
            supersedes_observation_ids: &[],
            responds_to_observation_ids: &[],
            writer_actor_id: "actor:test",
        })
        .unwrap();
        assert_eq!(id.as_str(), EMPTY_RESPONSE_LINK_ID);
    }

    #[test]
    fn observation_id_folds_the_kind_tag_free_subject() {
        // DD1: the content id folds the opaque subject id (kind-tag-free) under
        // `subjectId`, never the structural target, so a future rename of the
        // target's kind tag is projection-only. `review_subject_id` strips the
        // renamable `kind` tag (proven in `event::subject_id`).
        let (track_id, target) = synthetic_material();
        let id = build_observation_id(ObservationIdMaterial {
            track_id: &track_id,
            target: &target,
            title: "x",
            body_content_hash: None,
            body_content_type: None,
            tags: &[],
            confidence: None,
            supersedes_observation_ids: &[],
            responds_to_observation_ids: &[],
            writer_actor_id: "actor:test",
        })
        .unwrap();

        let expected_material = json!({
            "subjectId": review_subject_id(&target).unwrap(),
            "trackId": track_id.as_str(),
            "title": "x",
            "bodyContentHash": null,
            "tags": [],
            "confidence": null,
            "supersedesObservationIds": [],
            "writerActorId": "actor:test",
        });
        let expected = ObservationId::new(format!(
            "{}:{}",
            id_prefix::OBSERVATION,
            sha256_json_prefixed(&expected_material).unwrap()
        ));
        assert_eq!(id, expected);
    }

    #[test]
    fn response_links_fold_order_independently() {
        let (track_id, target) = synthetic_material();
        let a = ObservationId::new("obs:sha256:aaa");
        let b = ObservationId::new("obs:sha256:bbb");
        let build = |links: &[ObservationId]| {
            build_observation_id(ObservationIdMaterial {
                track_id: &track_id,
                target: &target,
                title: "x",
                body_content_hash: None,
                body_content_type: None,
                tags: &[],
                confidence: None,
                supersedes_observation_ids: &[],
                responds_to_observation_ids: links,
                writer_actor_id: "actor:test",
            })
            .unwrap()
        };
        // Set-equal links fold to one id regardless of the order they were authored in.
        assert_eq!(build(&[a.clone(), b.clone()]), build(&[b, a]));
    }

    #[test]
    fn response_links_dedupe_duplicate_entries() {
        let (track_id, target) = synthetic_material();
        let a = ObservationId::new("obs:sha256:aaa");
        let b = ObservationId::new("obs:sha256:bbb");
        let build = |links: &[ObservationId]| {
            build_observation_id(ObservationIdMaterial {
                track_id: &track_id,
                target: &target,
                title: "x",
                body_content_hash: None,
                body_content_type: None,
                tags: &[],
                confidence: None,
                supersedes_observation_ids: &[],
                responds_to_observation_ids: links,
                writer_actor_id: "actor:test",
            })
            .unwrap()
        };
        // A duplicate-bearing list folds to the same id as its deduped set: the
        // builder normalizes with sort *and* dedup, not a bare sort.
        assert_eq!(build(&[a.clone(), a.clone(), b.clone()]), build(&[a, b]));
    }
}
