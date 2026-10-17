//! Experimental initial capture under the binary's whole-command owner.
//! The immutable operation plan is recovery state; C4 remains the sole publisher.
use super::*;
use crate::model::{EngagementType, ReviewTargetRef, TargetRef};
use crate::session::append_progress::consumer::Consumer;
use crate::session::event::{EventType, WorkObjectProposedPayload};
use crate::session::store::backend::StoreBackend;
use crate::session::workflow::capture::{
    PreparedCaptureMaterial, capture_proposal_payload, prepare_capture_material,
};

/// Capture real Git input without claiming an immediately current reader cursor.
/// A configured whole-process owner is mandatory; safe callers cannot acquire it.
#[doc(hidden)]
pub fn capture_owned_change_revision(options: ChangeCaptureOptions) -> Result<serde_json::Value> {
    if !crate::session::append_progress::consumer::selected() {
        return Err(invalid_input(
            "owned_process_required; capture owner missing",
        ));
    }
    validate_operation_id(&options.operation_id)?;
    let descriptor = initial_descriptor(&options)?;
    options.capture.validate_change_input()?;
    let consumer = Consumer::begin(
        options.capture.repo(),
        options.capture.signing().required_progress_signer()?,
        writer_from_options(options.capture.repo(), options.capture.actor_id()),
    )?;
    let repo = crate::git::git_worktree_root(options.capture.repo())?;
    let material = prepare_capture_material(&repo, &options.capture)?;
    let request_hash = operation_request_hash(
        "owned_initial_capture_v1",
        &options.operation_id,
        &serde_json::json!({
            "capture": options.capture.operation_material(),
            "identityDescriptor": descriptor,
        }),
    )?;
    let plan_path = operation_plan_path(consumer.store_dir(), &options.operation_id);
    let existing = plan_path
        .try_exists()
        .map_err(|error| io_error("inspect capture plan", &plan_path, error))?;
    let plan = if existing {
        let retained = read_matching_plan(&plan_path, &options.operation_id, &request_hash)?;
        validate_retained_plan(&retained, &options, &material, &descriptor)?;
        retained
    } else {
        let plan = build_plan(
            &options,
            &material,
            &descriptor,
            request_hash,
            current_timestamp(),
            options.capture.signing(),
        )?;
        validate_signatures(&plan, options.capture.signing())?;
        persist_operation_plan(&plan_path, &plan)?;
        plan
    };
    // The directory barriers precede every publication, including a retry after
    // a crash between file sync and the original parent-directory sync.
    for path in [
        consumer.store_dir().join("operations"),
        consumer.store_dir().to_path_buf(),
    ] {
        fs::File::open(&path)
            .and_then(|file| file.sync_all())
            .map_err(|error| io_error("sync capture operation directory", &path, error))?;
    }
    let current = prepare_capture_material(&repo, &options.capture)?;
    if current.fingerprint != material.fingerprint || current.artifact != material.artifact {
        return Err(invalid_input(
            "capture source changed before append; restore the retained source or use a new operation id",
        ));
    }
    consumer.validate()?;
    crate::session::object_artifact::write_prepared_object_artifact_to(
        &StoreBackend::Local(consumer.store_dir().to_path_buf()),
        &material.fingerprint,
        material.artifact.clone(),
    )?;
    consumer.validate()?;
    let (events, complete) = append_plan(&plan, |event| {
        consumer.append_acknowledged(&plan.operation_id, event)
    })?;
    let created = events
        .iter()
        .filter(|event| event.event.outcome == ChangeOperationEventOutcomeV1::Created)
        .count();
    let mut derived = DerivedWriteAggregate::default();
    derived.add(consumer.derived_acknowledgement(), []);
    let mut diagnostics = Vec::new();
    let mut acknowledgement = derived.finish(created, events.len() - created, &mut diagnostics);
    acknowledgement.operation_receipt = if existing {
        OperationReceiptAcknowledgementV1::existing(plan.operation_id.clone())
    } else {
        OperationReceiptAcknowledgementV1::recorded(plan.operation_id.clone())
    };
    consumer.validate()?;
    // A different schema intentionally cannot be mistaken for the public
    // currentness-qualified capture receipt. No cursor or visibility token.
    Ok(serde_json::json!({
        "schema": "pointbreak.owned-change-capture-receipt.v1",
        "version": 1,
        "operationId": plan.operation_id,
        "changeId": plan.change_id,
        "revision": ChangeCaptureRevisionV1 {
            id: material.fingerprint.revision_id.clone(),
            revision_id: material.fingerprint.revision_id,
            object_id: material.fingerprint.object_id,
            summary: options.capture.summary().map(str::to_owned),
            base: Some(material.fingerprint.base),
            target: Some(material.fingerprint.target),
            object_artifact_content_hash: material.artifact.content_hash,
        },
        "diffstat": material.diffstat,
        "acknowledgement": acknowledgement,
        "events": events,
        "complete": complete,
        "diagnostics": diagnostics,
    }))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OwnedCaptureEventReceipt {
    #[serde(flatten)]
    event: ChangeOperationEventReceiptV1,
    append_acknowledgement: serde_json::Value,
}

fn append_plan(
    plan: &ChangeOperationPlanV1,
    mut append: impl FnMut(&ShoreEvent) -> Result<(EventWriteOutcome, bool, serde_json::Value)>,
) -> Result<(Vec<OwnedCaptureEventReceipt>, bool)> {
    let mut events = Vec::new();
    for event in &plan.events {
        let (outcome, finalized, append_acknowledgement) = append(event)?;
        events.push(OwnedCaptureEventReceipt {
            event: event_receipt(event, outcome),
            append_acknowledgement,
        });
        if !finalized {
            return Ok((events, false));
        }
    }
    Ok((events, true))
}

fn initial_descriptor(options: &ChangeCaptureOptions) -> Result<ChangeIdentityDescriptorV1> {
    match &options.transition {
        ChangeCaptureTransitionV1::Initial {
            identity_descriptor,
        } if matches!(
            identity_descriptor,
            ChangeIdentityDescriptorV1::OpaqueNonce { .. }
        ) =>
        {
            Ok(identity_descriptor.clone())
        }
        _ => Err(invalid_input(
            "owned capture supports only an explicit initial nonce; advance and consolidation require a current reader",
        )),
    }
}

fn build_plan(
    options: &ChangeCaptureOptions,
    material: &PreparedCaptureMaterial,
    descriptor: &ChangeIdentityDescriptorV1,
    request_hash: String,
    occurred_at: String,
    signing: &EventSigningOptions,
) -> Result<ChangeOperationPlanV1> {
    let fingerprint = &material.fingerprint;
    let writer = writer_from_options(options.capture.repo(), options.capture.actor_id());
    let change_id = crate::model::derive_change_id(descriptor)?;
    let proposal = capture_proposal_payload(
        fingerprint,
        &material.artifact,
        &options.capture,
        crate::session::fingerprint::engagement_id_from_root(&fingerprint.revision_id),
    );
    let subject = TargetRef::Review(ReviewTargetRef::Revision {
        revision_id: fingerprint.revision_id.clone(),
    });
    let mut event = ShoreEvent::new(
        EventType::WorkObjectProposed,
        WorkObjectProposedPayload::idempotency_key(&subject)?,
        EventTarget::for_generative_move(
            JournalId::new("journal:default"),
            EngagementType::Review,
            subject,
            None,
        )?,
        writer.clone(),
        proposal,
        occurred_at.clone(),
    )?;
    sign_event_if_requested(&mut event, signing)?;
    let events = vec![
        event,
        operation_event(
            &options.operation_id,
            "change-declaration",
            build_change_declared(
                descriptor.clone(),
                operation_nonce(&options.operation_id, "change-declaration")?,
            )?,
            writer.clone(),
            occurred_at.clone(),
            signing,
        )?,
        operation_event(
            &options.operation_id,
            "membership-assertion",
            build_membership_asserted(
                &change_id,
                &fingerprint.revision_id,
                operation_nonce(&options.operation_id, "membership-assertion")?,
            )?,
            writer,
            occurred_at,
            signing,
        )?,
    ];
    Ok(ChangeOperationPlanV1 {
        schema: CHANGE_OPERATION_SCHEMA_V1.to_owned(),
        operation_id: options.operation_id.clone(),
        request_hash,
        change_id,
        capture_revision: Some(RevisionRefV1::new(
            fingerprint.revision_id.clone(),
            material.artifact.content_hash.clone(),
        )?),
        graph_preconditions: Vec::new(),
        events,
    })
}

fn validate_retained_plan(
    plan: &ChangeOperationPlanV1,
    options: &ChangeCaptureOptions,
    material: &PreparedCaptureMaterial,
    descriptor: &ChangeIdentityDescriptorV1,
) -> Result<()> {
    let first = plan
        .events
        .first()
        .ok_or_else(|| invalid_input("empty retained capture plan"))?;
    validate_signatures(plan, options.capture.signing())?;
    // Reconstruct only unsigned semantic inputs: retries never ask a signer to
    // mint replacement bytes for an event already frozen in the durable plan.
    let expected = build_plan(
        options,
        material,
        descriptor,
        plan.request_hash.clone(),
        first.occurred_at.clone(),
        &EventSigningOptions::default(),
    )?;
    let mut unsigned = plan.clone();
    for event in &mut unsigned.events {
        event.signer = None;
        event.signature = None;
    }
    if unsigned != expected {
        return Err(invalid_input(
            "retained capture inputs or exact source changed; restore original inputs or use a new operation id",
        ));
    }
    Ok(())
}

fn validate_signatures(plan: &ChangeOperationPlanV1, signing: &EventSigningOptions) -> Result<()> {
    use crate::crypto::EventVerificationStatus;
    let signer = signing.required_progress_signer()?.signer_id();
    for event in &plan.events {
        let effective = crate::session::event::resolve_effective_signer(event)
            .map_err(|_| invalid_input("capture plan requires signed events"))?;
        let status =
            crate::session::verify_event_signature(event, &crate::session::TrustSet::default())?;
        if &effective != signer
            || !matches!(
                status,
                EventVerificationStatus::Valid | EventVerificationStatus::UntrustedKey
            )
        {
            return Err(invalid_input(
                "capture plan signature does not match the required signer and exact event",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{EventSignatureBytes, SignerId};
    use crate::keys::FileEd25519Signer;
    use crate::session::workflow::capture::{CaptureOptions, WorktreeSpec};

    struct VerifyOnlySigner(SignerId);
    impl EventSigner for VerifyOnlySigner {
        fn signer_id(&self) -> &SignerId {
            &self.0
        }
        fn sign_event_message(&self, _: &[u8]) -> Result<EventSignatureBytes> {
            panic!("retry must reuse original signatures")
        }
    }

    fn options(repo: &Path) -> ChangeCaptureOptions {
        ChangeCaptureOptions::initial(
            "change-operation:owned-capture-plan",
            CaptureOptions::new(repo)
                .with_worktree(WorktreeSpec::new().with_include_untracked())
                .with_actor_id(ActorId::new("actor:capture-plan-test"))
                .sign_with(FileEd25519Signer::from_seed([23; 32])),
            ChangeIdentityDescriptorV1::opaque_nonce([27; 32]),
        )
    }

    #[test]
    fn retained_capture_plan_reuses_signed_bytes_and_rejects_changed_source() {
        let repo = tempfile::tempdir().unwrap();
        let output = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(output.status.success());
        fs::write(
            repo.path().join("actual.txt"),
            "original captured content\n",
        )
        .unwrap();
        let original = options(repo.path());
        let descriptor = initial_descriptor(&original).unwrap();
        let material = prepare_capture_material(repo.path(), &original.capture).unwrap();
        let plan = build_plan(
            &original,
            &material,
            &descriptor,
            "request".into(),
            "2026-10-16T12:00:00Z".into(),
            original.capture.signing(),
        )
        .unwrap();
        let retained_bytes = serde_json::to_vec(&plan).unwrap();
        assert_eq!(
            plan.change_id,
            crate::model::derive_change_id(&descriptor).unwrap()
        );
        assert_eq!(plan.events.len(), 3);
        let mut reordered = plan.clone();
        reordered.events.swap(0, 1);
        assert!(validate_retained_plan(&reordered, &original, &material, &descriptor).is_err());
        let mut shortened = plan.clone();
        shortened.events.pop();
        assert!(validate_retained_plan(&shortened, &original, &material, &descriptor).is_err());
        let mut calls = 0;
        let (partial, complete) = append_plan(&plan, |_| {
            calls += 1;
            Ok((EventWriteOutcome::Created, calls < 2, serde_json::json!({"appendSettlement": if calls < 2 {"confirmed"} else {"unsettled"}})))
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(partial.len(), 2);
        assert!(!complete);
        calls = 0;
        assert!(
            append_plan(&plan, |_| {
                calls += 1;
                Err(invalid_input("unknown append outcome"))
            })
            .is_err()
        );
        assert_eq!(calls, 1);
        let mut retry = options(repo.path());
        retry.capture = retry.capture.sign_with(VerifyOnlySigner(
            FileEd25519Signer::from_seed([23; 32]).signer_id().clone(),
        ));
        validate_retained_plan(&plan, &retry, &material, &descriptor).unwrap();
        assert_eq!(serde_json::to_vec(&plan).unwrap(), retained_bytes);
        let mut unsigned = plan.clone();
        unsigned.events[1].signature = None;
        assert!(validate_retained_plan(&unsigned, &retry, &material, &descriptor).is_err());
        let mut altered = plan.clone();
        altered.events[1].occurred_at = "2026-10-17T12:00:00Z".into();
        assert!(validate_retained_plan(&altered, &retry, &material, &descriptor).is_err());
        retry.capture = retry
            .capture
            .sign_with(FileEd25519Signer::from_seed([24; 32]));
        assert!(validate_retained_plan(&plan, &retry, &material, &descriptor).is_err());
        fs::write(repo.path().join("actual.txt"), "changed captured content\n").unwrap();
        let changed = prepare_capture_material(repo.path(), &original.capture).unwrap();
        assert_ne!(material.fingerprint, changed.fingerprint);
        assert!(validate_retained_plan(&plan, &original, &changed, &descriptor).is_err());
        assert!(!repo.path().join(".git/pointbreak").exists());
    }

    #[test]
    fn owned_capture_refuses_missing_owner_and_unsupported_inputs_before_store_access() {
        let parent = tempfile::tempdir().unwrap();
        let absent = parent.path().join("never-created");
        assert!(
            capture_owned_change_revision(options(&absent))
                .unwrap_err()
                .to_string()
                .contains("owned_process_required")
        );
        let advance = ChangeCaptureOptions::advance(
            "change-operation:advance",
            CaptureOptions::new(&absent),
            "unused",
            ChangeAdvanceV1::Replace,
        );
        assert!(initial_descriptor(&advance).is_err());
        assert!(
            CaptureOptions::new(&absent)
                .with_supersedes(vec![RevisionId::new("revision:unsupported")])
                .validate_change_input()
                .is_err()
        );
        assert!(!absent.exists());
    }
}
