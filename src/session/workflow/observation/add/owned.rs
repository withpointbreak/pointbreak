//! One signed Revision-level observation on an explicitly enrolled repository.
use serde::{Deserialize, Serialize};

use super::*;
use crate::canonical_hash::{canonical_json_bytes, sha256_bytes_hex};
use crate::crypto::{EventSignatureBytes, EventVerificationStatus, verify_ed25519_strict};
use crate::session::append_progress::consumer::{
    CaptureAnchor, Consumer, observation_operation_id, take_append_result, with_cursor_admission,
};
use crate::session::event::{WorkObjectProposal, WorkObjectProposedPayload};
use crate::session::{EventStore, ReviewCursorV1, ReviewSourceBindingV1};
use crate::storage::{CreateOutcome, Durability};

const SCHEMA: &str = "pointbreak.owned-observation-plan.v1";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Plan {
    schema: String,
    cursor: String,
    anchor: CaptureAnchor,
    event: ShoreEvent,
    signature: EventSignatureBytes,
}

fn message(cursor: &str, anchor: &CaptureAnchor, event: &ShoreEvent) -> Result<Vec<u8>> {
    canonical_json_bytes(
        &json!({"domain": SCHEMA, "cursor":cursor, "anchor":anchor, "event":event}),
    )
}

fn invalid(reason: &str) -> ShoreError {
    ShoreError::WorkflowInputInvalid {
        reason: reason.into(),
    }
}

pub(super) fn record(options: ObservationAddOptions) -> Result<ObservationAddResult> {
    let token = options
        .review_cursor
        .as_deref()
        .ok_or_else(|| invalid("enrolled observation requires a review cursor"))?;
    let cursor = ReviewCursorV1::decode_token(token)?;
    if cursor.source_binding != ReviewSourceBindingV1::Captured
        || !cursor.selected_current_revisions.contains(&cursor.revision)
        || !cursor.blocking_diagnostics.is_empty()
        || options.target != ObservationTargetSelector::revision()
        || options.revision_id.is_some()
        || options.exact_revision_id.is_some()
        || !options.supersedes_observation_ids.is_empty()
        || !options.responds_to_observation_ids.is_empty()
    {
        return Err(invalid(
            "enrolled observation requires a captured current Revision-level target",
        ));
    }
    let repo = crate::git::git_worktree_root(&options.repo)?;
    #[cfg(target_os = "macos")]
    let admission_repo = repo.as_path();
    // Admit the caller's NTFS worktree root. Git can spell the same root as a DOS path.
    #[cfg(windows)]
    let admission_repo = options.repo.as_path();
    let store = crate::paths::CommonDirPaths::resolve(&repo)?.store_dir();
    #[cfg(windows)]
    let store = store
        .canonicalize()
        .map_err(|e| ShoreError::Message(format!("resolve observation store: {e}")))?;
    let writer = writer_from_options(&repo, options.actor_id.as_ref());
    let signer = options.signing.required_progress_signer()?;
    let revision = &cursor.revision.revision_id;
    let target = ReviewTargetRef::Revision {
        revision_id: revision.clone(),
    };
    let title = required_title(options.title.as_deref())?;
    let prepared = PreparedObservation::new(&options, title, target.clone(), revision, &writer)?;
    if prepared.body_bytes.is_some() {
        return Err(invalid("enrolled observation supports inline bodies only"));
    }
    let op = observation_operation_id(&prepared.key);
    let dir = store.join("operations");
    let path = dir.join(format!("{}.json", sha256_bytes_hex(op.as_bytes())));
    let existing = path
        .try_exists()
        .map_err(|e| ShoreError::Message(e.to_string()))?;
    // New writes validate the cursor and its canonical capture carrier in the same
    // read phase. An interrupted write instead uses its original signed admission.
    let admission = if existing {
        None
    } else {
        Some(with_cursor_admission(
            admission_repo,
            writer.actor_id.as_str(),
            token,
            |context, anchor| {
                let key =
                    WorkObjectProposedPayload::idempotency_key(&TargetRef::Review(target.clone()))?;
                let bytes = context.selected_event_bytes(&sha256_bytes_hex(key.as_bytes()))?;
                let proposal: ShoreEvent = serde_json::from_slice(&bytes)?;
                let payload: WorkObjectProposedPayload =
                    serde_json::from_value(proposal.payload.clone())?;
                if proposal.event_type != EventType::WorkObjectProposed
                    || proposal.idempotency_key != key
                    || !matches!(payload.work_object, WorkObjectProposal::Revision { revision: r, object_artifact_content_hash, .. } if &r.id == revision && object_artifact_content_hash == cursor.revision.object_artifact_content_hash)
                {
                    return Err(invalid(
                        "observation proposal differs from the exact cursor",
                    ));
                }
                let after = context.observe()?;
                if after.progress_epoch() != anchor.epoch
                    || after.head() != anchor.head
                    || after.prefix_sha256() != anchor.prefix
                {
                    return Err(invalid(
                        "observation admission changed during proposal read",
                    ));
                }
                Ok((anchor, proposal.target.journal_id))
            },
        )?)
    };
    let consumer = Consumer::begin(admission_repo, signer, writer.clone())?;
    if consumer.store_dir() != store {
        return Err(invalid("observation store changed"));
    }
    #[cfg(windows)]
    let consumer = consumer.with_preparation_directories(false)?;
    let plan = match admission {
        Some((anchor, journal)) => {
            let event = prepared.event(journal, writer, current_timestamp(), &options.signing)?;
            consumer.validate_capture(&anchor, &op, std::slice::from_ref(&event))?;
            let signature = signer.sign_event_message(&message(token, &anchor, &event)?)?;
            let plan = Plan {
                schema: SCHEMA.into(),
                cursor: token.into(),
                anchor,
                event,
                signature,
            };
            let bytes = canonical_json_bytes(&serde_json::to_value(&plan)?)?;
            match LocalStorage::new(&dir).create_file_exclusive(
                &path,
                &bytes,
                Durability::Durable,
            )? {
                CreateOutcome::Created => plan,
                CreateOutcome::AlreadyExists => {
                    return Err(invalid(
                        "observation plan already exists; retry the original observation",
                    ));
                }
            }
        }
        None => {
            let file =
                crate::session::store::authority_lock::open_identity_path(&path, false, false)?;
            let plan: Plan = serde_json::from_reader(file)?;
            if plan.cursor != token {
                return Err(invalid(
                    "retained observation admission or signer differs: retry the original cursor or verify the exact Revision and use a new idempotency key",
                ));
            }
            if plan.schema != SCHEMA
                || verify_ed25519_strict(
                    signer.signer_id(),
                    &message(token, &plan.anchor, &plan.event)?,
                    plan.signature.as_str(),
                )? != EventVerificationStatus::Valid
            {
                return Err(invalid("retained observation admission or signer differs"));
            }
            let expected = prepared.event(
                plan.event.target.journal_id.clone(),
                writer,
                plan.event.occurred_at.clone(),
                &EventSigningOptions::default(),
            )?;
            let mut unsigned = plan.event.clone();
            unsigned.signer = None;
            unsigned.signature = None;
            if unsigned != expected {
                return Err(invalid("retained observation inputs differ"));
            }
            plan
        }
    };
    if crate::session::event::resolve_effective_signer(&plan.event)
        .ok()
        .as_ref()
        != Some(signer.signer_id())
    {
        return Err(invalid("retained observation event signer differs"));
    }
    let events = std::slice::from_ref(&plan.event);
    consumer.validate_capture(&plan.anchor, &op, events)?;
    let barriers = [path.clone(), dir, store.clone()];
    for file in &barriers {
        consumer.sync_preparation(file)?;
    }
    consumer.finish_preparation(
        admission_repo,
        &op,
        events,
        &[path],
        &barriers,
        Some(plan.anchor),
    )?;
    let write = EventStore::open(&store).record_event_once_acknowledged(&plan.event)?;
    let (_, settled, _) = take_append_result()?;
    if !settled {
        return Err(invalid(
            "observation append remains unsettled; retry the original observation",
        ));
    }
    Ok(prepared.result(revision.clone(), plan.event.event_id, write))
}
