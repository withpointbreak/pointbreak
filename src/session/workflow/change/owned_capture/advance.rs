//! Capture advances at a signed admission boundary.
use super::*;
use crate::session::append_progress::consumer::{CaptureAnchor, capture_anchor};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SignedAdvancePlan {
    schema: String,
    plan: ChangeOperationPlanV1,
    anchor: CaptureAnchor,
    signature: crate::crypto::EventSignatureBytes,
}

fn signature_message(
    schema: &str,
    plan: &ChangeOperationPlanV1,
    anchor: &CaptureAnchor,
) -> Result<Vec<u8>> {
    crate::canonical_hash::canonical_json_bytes(&serde_json::json!({
        "domain":schema, "plan":plan, "anchor":anchor,
    }))
}

pub(super) fn capture(options: ChangeCaptureOptions) -> Result<serde_json::Value> {
    validate_operation_id(&options.operation_id)?;
    options.capture.validate_change_input()?;
    let ChangeCaptureTransitionV1::Advance {
        review_cursor,
        advance,
        additional_predecessors,
    } = &options.transition
    else {
        return Err(invalid_input("capture advance required"));
    };
    let consolidation = !additional_predecessors.is_empty();
    let (schema, request_domain) = match (advance, consolidation) {
        (ChangeAdvanceV1::Replace, false) => (
            "pointbreak.owned-replacement-plan.v1",
            "owned_replace_capture_v1",
        ),
        (ChangeAdvanceV1::Parallel, false) => (
            "pointbreak.owned-parallel-plan.v1",
            "owned_parallel_capture_v1",
        ),
        #[cfg(target_os = "macos")]
        (ChangeAdvanceV1::Replace, true) => (
            "pointbreak.owned-consolidation-plan.v1",
            "owned_consolidation_capture_v1",
        ),
        _ => {
            return Err(invalid_input(
                "additional predecessors require macOS owned replacement",
            ));
        }
    };
    let cursor = crate::session::ReviewCursorV1::decode_token(review_cursor)?;
    if cursor.source_binding != crate::session::ReviewSourceBindingV1::Captured
        || !cursor.selected_current_revisions.contains(&cursor.revision)
        || !cursor.blocking_diagnostics.is_empty()
    {
        return Err(invalid_input(
            "owned advance requires an exact captured current Revision",
        ));
    }
    let mut predecessors = Vec::new();
    if *advance == ChangeAdvanceV1::Replace {
        predecessors.push(cursor.revision.clone());
        for predecessor in additional_predecessors {
            if cursor
                .selected_current_revisions
                .binary_search(predecessor)
                .is_err()
            {
                return Err(invalid_input(
                    "every consolidation predecessor must be an exact current member",
                ));
            }
            predecessors.push(predecessor.clone());
        }
        predecessors.sort();
        predecessors.dedup();
        if predecessors.len() == 1
            && (consolidation || cursor.selected_current_revisions.len() != 1)
        {
            return Err(invalid_input(
                "owned replacement requires one current Revision or distinct explicit predecessors",
            ));
        }
    }
    let repo = crate::git::git_worktree_root(options.capture.repo())?;
    #[cfg(target_os = "macos")]
    let admission_repo = repo.as_path();
    #[cfg(windows)]
    let admission_repo = options.capture.repo();
    let store = crate::paths::CommonDirPaths::resolve(&repo)?.store_dir();
    // Git may return a DOS path while the retained NTFS root uses a verbatim path.
    #[cfg(windows)]
    let store = store
        .canonicalize()
        .map_err(|error| io_error("resolve capture store", &store, error))?;
    let plan_path = operation_plan_path(&store, &options.operation_id);
    let existing = plan_path
        .try_exists()
        .map_err(|error| io_error("inspect advance plan", &plan_path, error))?;
    // This read phase owns no mutation guard. The detached anchor is checked
    // again under preparation's publication lock before any plan/artifact write.
    let admission = if existing {
        None
    } else {
        Some(capture_anchor(
            admission_repo,
            writer_from_options(&repo, options.capture.actor_id())
                .actor_id
                .as_str(),
            review_cursor,
        )?)
    };
    let consumer = Consumer::begin(
        admission_repo,
        options.capture.signing().required_progress_signer()?,
        writer_from_options(&repo, options.capture.actor_id()),
    )?;
    if consumer.store_dir() != store {
        return Err(invalid_input("capture store changed"));
    }
    #[cfg(windows)]
    let consumer = consumer.with_preparation_directories(true)?;
    let material = prepare_capture_material(&repo, &options.capture)?;
    if material.fingerprint.revision_id == cursor.revision.revision_id
        || (consolidation
            && predecessors
                .iter()
                .any(|r| r.revision_id == material.fingerprint.revision_id))
    {
        return Err(invalid_input(
            "capture produced no new Revision; keep the existing exact cursor",
        ));
    }
    // Existing replacement and parallel operations must keep their original request hash.
    let mut inputs =
        serde_json::json!({"capture":options.capture.operation_material(),"cursor":review_cursor});
    if consolidation {
        inputs["predecessors"] = serde_json::to_value(&predecessors)?;
    }
    let request_hash = operation_request_hash(request_domain, &options.operation_id, &inputs)?;
    let retained = if existing {
        let bytes = fs::read(&plan_path)
            .map_err(|error| io_error("read advance plan", &plan_path, error))?;
        let retained: SignedAdvancePlan = serde_json::from_slice(&bytes)?;
        if retained.schema != schema
            || retained.plan.operation_id != options.operation_id
            || retained.plan.request_hash != request_hash
        {
            return Err(invalid_input(
                "capture operation id was already used with different inputs",
            ));
        }
        validate_signatures(&retained.plan, options.capture.signing())?;
        let signer = options.capture.signing().required_progress_signer()?;
        if crate::crypto::verify_ed25519_strict(
            signer.signer_id(),
            &signature_message(schema, &retained.plan, &retained.anchor)?,
            retained.signature.as_str(),
        )? != crate::crypto::EventVerificationStatus::Valid
        {
            return Err(invalid_input("advance plan admission signature mismatch"));
        }
        let occurred = retained
            .plan
            .events
            .first()
            .ok_or_else(|| invalid_input("empty advance plan"))?
            .occurred_at
            .clone();
        let expected = build_advance_plan(
            &predecessors,
            &options,
            &material,
            &cursor,
            request_hash,
            occurred,
            &EventSigningOptions::default(),
        )?;
        let mut unsigned = retained.plan.clone();
        for event in &mut unsigned.events {
            event.signer = None;
            event.signature = None;
        }
        if unsigned != expected {
            return Err(invalid_input(
                "retained capture source or inputs changed; restore original inputs or use a new operation id",
            ));
        }
        retained
    } else {
        let plan = build_advance_plan(
            &predecessors,
            &options,
            &material,
            &cursor,
            request_hash,
            current_timestamp(),
            options.capture.signing(),
        )?;
        let anchor = admission.ok_or_else(|| invalid_input("missing capture admission"))?;
        consumer.validate_capture(&anchor, &options.operation_id, &plan.events)?;
        let signature = options
            .capture
            .signing()
            .required_progress_signer()?
            .sign_event_message(&signature_message(schema, &plan, &anchor)?)?;
        let retained = SignedAdvancePlan {
            schema: schema.into(),
            plan,
            anchor,
            signature,
        };
        persist_advance_plan(&plan_path, &retained)?;
        retained
    };
    consumer.validate_capture(
        &retained.anchor,
        &options.operation_id,
        &retained.plan.events,
    )?;
    execute_capture(
        consumer,
        &options,
        material,
        retained.plan,
        existing,
        Some(retained.anchor),
    )
}

fn build_advance_plan(
    predecessors: &[RevisionRefV1],
    options: &ChangeCaptureOptions,
    material: &PreparedCaptureMaterial,
    cursor: &crate::session::ReviewCursorV1,
    request_hash: String,
    occurred_at: String,
    signing: &EventSigningOptions,
) -> Result<ChangeOperationPlanV1> {
    let revision = RevisionRefV1::new(
        material.fingerprint.revision_id.clone(),
        material.artifact.content_hash.clone(),
    )?;
    let writer = writer_from_options(options.capture.repo(), options.capture.actor_id());
    let mut events = vec![
        capture_proposal(
            options,
            material,
            writer.clone(),
            occurred_at.clone(),
            signing,
        )?,
        operation_event(
            &options.operation_id,
            "membership-assertion",
            build_membership_asserted(
                &cursor.change_id,
                &revision.revision_id,
                operation_nonce(&options.operation_id, "membership-assertion")?,
            )?,
            writer.clone(),
            occurred_at.clone(),
            signing,
        )?,
    ];
    for (index, predecessor) in predecessors.iter().enumerate() {
        let step = format!("relation-assertion-{index}");
        events.push(operation_event(
            &options.operation_id,
            &step,
            build_revision_relation_asserted(
                &cursor.change_id,
                revision.clone(),
                predecessor.clone(),
                operation_nonce(&options.operation_id, &step)?,
            )?,
            writer.clone(),
            occurred_at.clone(),
            signing,
        )?);
    }
    Ok(ChangeOperationPlanV1 {
        schema: CHANGE_OPERATION_SCHEMA_V1.into(),
        operation_id: options.operation_id.clone(),
        request_hash,
        change_id: cursor.change_id.clone(),
        capture_revision: Some(revision),
        graph_preconditions: vec![ChangeGraphPreconditionV1 {
            change_id: cursor.change_id.clone(),
            graph_token: cursor.change_graph_token.clone(),
        }],
        events,
    })
}

fn persist_advance_plan(path: &Path, plan: &SignedAdvancePlan) -> Result<()> {
    use crate::storage::{CreateOutcome, Durability, LocalStorage};
    let parent = path
        .parent()
        .ok_or_else(|| invalid_input("missing operation plan directory"))?;
    fs::create_dir_all(parent)
        .map_err(|error| io_error("create advance plan directory", parent, error))?;
    let bytes = crate::canonical_hash::canonical_json_bytes(&serde_json::to_value(plan)?)?;
    match LocalStorage::new(parent).create_file_exclusive(path, &bytes, Durability::Durable)? {
        CreateOutcome::Created => Ok(()),
        CreateOutcome::AlreadyExists => Err(invalid_input(
            "advance plan already exists; retry the original operation",
        )),
    }
}
