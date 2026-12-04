//! Closed private data requests; the binary owns the whole executor thread.
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

use super::{AuditLimits, OwnedDataCommand, ReadContext};
use crate::error::{Result, ShoreError};
use crate::session::derived_access::enrolled;
use crate::session::derived_access::locator::LocatorRead;
use crate::session::derived_access::sqlite::SqliteSemantic;

#[doc(hidden)]
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnedDataOperation {
    Identity,
    Rebuild,
    ReadChanges,
    ReviewCursor {
        #[serde(rename = "changeId")]
        change_id: crate::model::ChangeId,
        #[serde(rename = "revisionId", default)]
        revision_id: Option<crate::model::RevisionId>,
    },
}

#[doc(hidden)]
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OwnedDataRequest {
    pub version: u32,
    pub repository: PathBuf,
    pub request_id: String,
    pub enrollment_actor: String,
    pub operation: OwnedDataOperation,
    #[serde(default)]
    pub limits: AuditLimits,
}

/// The non-Send token is minted only by the unsafe binary bootstrap. This
/// function neither enters process ownership nor accepts arbitrary SQL.
#[doc(hidden)]
pub fn run_owned_data_request(
    owner: &OwnedDataCommand,
    request: OwnedDataRequest,
    cancelled: Arc<AtomicBool>,
) -> Result<serde_json::Value> {
    super::owner::require_quiescent()?;
    if !super::owner::data_selected() || request.version != 1 {
        return Err(ShoreError::Message(
            "owned_process_required; invalid data request".into(),
        ));
    }
    let _work = super::enter_data_work(request.limits, cancelled.clone())?;
    let mut context = ReadContext::for_operation(
        owner,
        &request.repository,
        &request.request_id,
        &request.enrollment_actor,
        matches!(request.operation, OwnedDataOperation::Rebuild),
    )?;
    match request.operation {
        OwnedDataOperation::Identity => context.identity_document(),
        OwnedDataOperation::Rebuild => {
            let publication = enrolled::rebuild(&mut context, cancelled.clone())?;
            #[cfg(windows)]
            {
                super::data_work_checkpoint()?;
                owner.history.borrow_mut().stage(
                    cancelled,
                    _work.0.deadline(),
                    context.history.for_request(),
                );
            }
            Ok(serde_json::json!({"version":1,"operation":"rebuild","publication":publication}))
        }
        OwnedDataOperation::ReviewCursor {
            change_id,
            revision_id,
        } => {
            let (selection, _) = current_cursor(&context, &change_id, revision_id.as_ref(), None)?;
            Ok(
                serde_json::json!({"version":1,"operation":"review_cursor","reviewCursor":selection}),
            )
        }
        OwnedDataOperation::ReadChanges => {
            enrolled::read(&context, None, |db, checkpoint, receipt| {
                let LocatorRead::Ready(changes) =
                    SqliteSemantic::materialized_change_projection_on(db, checkpoint.truth_cursor)
                        .map_err(|error| ShoreError::Message(error.to_string()))?
                else {
                    return Err(ShoreError::Message(
                        "enrolled generation is stale; explicit rebuild required".into(),
                    ));
                };
                let facade = crate::documents::ChangeDocumentFacadeV1::new(
                    changes.projection,
                    changes.document_projection,
                )?;
                Ok(serde_json::json!({"version":1,"operation":"read_changes",
                    "minimumReaderProfile":receipt.minimum_reader_profile,
                    "generationId":receipt.publication_generation_id,
                    "authorityCursor":checkpoint.authority_cursor,
                    "generationEpoch":checkpoint.truth_cursor.epoch,
                    "head":checkpoint.truth_cursor.sequence,
                    "changes":facade.list_document()}))
            })
        }
    }
}

/// Private binary-only callback. It can compose detached documents but cannot
/// acquire or retain a raw SQL connection. Final admission follows the callback.
#[doc(hidden)]
pub fn with_owned_inspector_request<T>(
    owner: &OwnedDataCommand,
    repository: &std::path::Path,
    request_id: &str,
    enrollment_actor: &str,
    limits: AuditLimits,
    cancelled: Arc<AtomicBool>,
    compose: impl FnOnce(
        &mut crate::session::derived_access::enrolled_inspector::OwnedInspectorReader<'_>,
    ) -> Result<T>,
) -> Result<T> {
    super::require_quiescent_data()?;
    let _work = super::enter_data_work(limits, cancelled)?;
    let context =
        ReadContext::for_operation(owner, repository, request_id, enrollment_actor, false)?;
    crate::session::derived_access::enrolled::with_request_pin(&context, |pin| {
        let mut reader =
            crate::session::derived_access::enrolled_inspector::OwnedInspectorReader::from_pin(
                pin, repository,
            )?;
        let value = compose(&mut reader)?;
        reader.finish()?;
        Ok(value)
    })
}

/// One bounded current projection and completed progress fence. Both observations
/// must agree; no authority replay, rebuild or mutation is hidden in this read.
pub(super) fn current_cursor(
    context: &ReadContext,
    change_id: &crate::model::ChangeId,
    revision_id: Option<&crate::model::RevisionId>,
    expected_token: Option<&str>,
) -> Result<(
    crate::session::ReviewCursorSelectionV1,
    super::consumer::CaptureAnchor,
)> {
    let before = context.observe()?;
    let selection = enrolled::read(context, None, |db, checkpoint, _| {
        let count: i64 = db
            .query_row(
                "SELECT count(*) FROM (SELECT 1 FROM semantic_change_fact LIMIT 8193)",
                [],
                |row| row.get(0),
            )
            .map_err(|error| ShoreError::Message(error.to_string()))?;
        if count > 8192 {
            return Err(ShoreError::Message(
                "replacement graph closure limit".into(),
            ));
        }
        let LocatorRead::Ready(current) =
            SqliteSemantic::materialized_change_projection_on(db, checkpoint.truth_cursor)
                .map_err(|error| ShoreError::Message(error.to_string()))?
        else {
            return Err(ShoreError::Message(
                "replacement projection stale; explicit recovery required".into(),
            ));
        };
        let change = current
            .projection
            .changes
            .get(change_id)
            .ok_or_else(|| ShoreError::Message("replacement Change is absent".into()))?;
        if let Some(token) = expected_token {
            crate::session::workflow::validate_review_cursor_for_transition(
                token,
                change,
                &current.document_projection,
            )
            .map_err(|error| ShoreError::Message(error.to_string()))?;
        }
        crate::session::select_review_cursor(
            change,
            &current.document_projection,
            revision_id,
            false,
            crate::session::ReviewSourceBindingV1::Captured,
        )
        .map_err(|error| ShoreError::Message(error.to_string()))
    })?;
    if context.observe()? != before {
        return Err(ShoreError::Message("replacement read changed".into()));
    }
    Ok((
        selection,
        super::consumer::CaptureAnchor {
            epoch: before.progress_epoch().into(),
            head: before.head(),
            prefix: before.prefix_sha256().into(),
        },
    ))
}
