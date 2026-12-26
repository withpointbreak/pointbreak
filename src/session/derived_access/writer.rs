//! Product write coordination around disposable derived access.
//!
//! The coordinator is a two-state machine. `AdmissionEligible` attempts the
//! existing current-generation admission at publication, followed by truth
//! publication, receipt finalization, and catch-up. Construction does not sample
//! generation availability. `DegradedLoose` deliberately bypasses all derived
//! work and invokes the authoritative publisher exactly once. Missing, stale,
//! corrupt, or ambiguous derived state at publication selects the latter
//! state; it cannot make an otherwise valid loose write unavailable.
//!
//! A busy derived writer lock is transient, not degradation. Each coordinator
//! may wait for it for a small total budget over its lifetime. A lock that
//! stays held longer still lets truth publish, but through a deferred receipt
//! (see `deferred`). The same append tries to settle that receipt as soon as
//! its record is published, while its caller still holds store authority, so
//! another process cannot append in between. Otherwise the next holder of the
//! writer lock in this process settles it. A receipt that outlives neither is
//! an authority gap that only a rebuild closes.
//!
//! An eligible coordinator may transition to degraded before truth publication
//! if admission fails for any other reason, or after publication if receipt
//! finalization fails. It never transitions in the other direction: rebuilding
//! and admitting a new immutable generation requires a fresh coordinator.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use super::cursor::{AppendResolution, DeferredPublication};
use super::deferred;
use super::interaction::{RECOVERY_ACTION, claim_unavailable_hint};
use super::lifecycle::DerivedAccessLifecycle;
#[cfg(any(test, feature = "longitudinal-counting"))]
use super::product_contract::DerivedAccessAvailability;
use super::sqlite::{AppendCrashPoint, StoreWriterLock, WriterLockError};
#[cfg(any(test, feature = "longitudinal-counting"))]
use crate::bench_support::longitudinal::{
    LongitudinalDerivedAccessPhaseV1 as Phase, enter_derived_access_phase_v1,
};
use crate::error::{Result, ShoreError};
use crate::session::acknowledgement::EventWriteAcknowledgement;
use crate::session::event::ShoreEvent;
use crate::session::{
    DerivedVisibilityTokenV1, DerivedWriteAvailabilityV1, EventWriteOutcome, ProjectionDiagnostic,
};

const MAX_DIAGNOSTICS: usize = 8;
const MAX_DIAGNOSTIC_MESSAGE_BYTES: usize = 512;
/// Total time one coordinator's appends may spend waiting for a busy derived
/// writer lock over its lifetime. An attempt without waiting is always allowed.
const LOCK_WAIT_BUDGET: Duration = Duration::from_millis(100);
/// Admission leaves this much of the budget for settling the receipt it is
/// about to defer.
const ADMISSION_RESERVE: Duration = Duration::from_millis(50);
/// Time a closing coordinator may wait for the lock when it still holds
/// unsettled receipts. They are lost with the process and only an explicit
/// rebuild repairs that, so this is far longer than an append may wait. Write
/// workflows drop their store before their store authority guard, so no other
/// process can append during the wait.
const DROP_WAIT_BUDGET: Duration = Duration::from_secs(2);
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(5);
#[cfg(any(test, feature = "longitudinal-counting"))]
const QUALIFICATION_WRITER_ATTEMPTS: usize = 32;
#[cfg(any(test, feature = "longitudinal-counting"))]
const QUALIFICATION_WRITER_RETRY_INTERVAL: Duration = Duration::from_millis(20);
pub(crate) const DEFERRED_RECEIPT_DIAGNOSTIC_CODE: &str = "derived_access_receipt_deferred";
static ATTEMPT_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static PROCESS_DIAGNOSTICS: OnceLock<Mutex<VecDeque<DerivedWriteDiagnostic>>> = OnceLock::new();

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DerivedWriteDiagnostic {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

impl From<DerivedWriteDiagnostic> for ProjectionDiagnostic {
    fn from(diagnostic: DerivedWriteDiagnostic) -> Self {
        Self {
            code: diagnostic.code.into(),
            message: diagnostic.message,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum DerivedWriteMode {
    AdmissionEligible = 0,
    DegradedLoose = 1,
}

impl DerivedWriteMode {
    fn load(value: &AtomicU8) -> Self {
        match value.load(Ordering::Acquire) {
            0 => Self::AdmissionEligible,
            1 => Self::DegradedLoose,
            _ => unreachable!("derived write mode has a closed representation"),
        }
    }
}

#[derive(Debug)]
pub(crate) struct DerivedWriteCoordinator {
    store_root: PathBuf,
    lifecycle: Option<DerivedAccessLifecycle>,
    mode: AtomicU8,
    process_hint: Mutex<DerivedWriteDiagnostic>,
    diagnostics: Mutex<VecDeque<DerivedWriteDiagnostic>>,
    /// Nanoseconds already spent waiting for the derived writer lock.
    lock_wait_spent: AtomicU64,
}

impl DerivedWriteCoordinator {
    /// Prepare a writer; admit the then-current generation at publication.
    pub(crate) fn new(lifecycle: DerivedAccessLifecycle) -> Result<Self> {
        let store_root = lifecycle.store_root().to_path_buf();
        Ok(Self {
            store_root,
            lifecycle: Some(lifecycle),
            mode: AtomicU8::new(DerivedWriteMode::AdmissionEligible as u8),
            process_hint: Mutex::new(unavailable_diagnostic(
                "no usable derived generation is current",
            )),
            diagnostics: Mutex::new(VecDeque::new()),
            lock_wait_spent: AtomicU64::new(0),
        })
    }

    /// Require a current generation for a qualification append. Product writes
    /// deliberately degrade when publication admission finds disposable state
    /// busy; the evidence route uses its bounded retry at that boundary.
    #[cfg(any(test, feature = "longitudinal-counting"))]
    pub(crate) fn new_for_qualification(lifecycle: DerivedAccessLifecycle) -> Result<Self> {
        let status = lifecycle
            .status_read_only()
            .map_err(|error| ShoreError::Message(error.to_string()))?;
        if status.availability != DerivedAccessAvailability::Current {
            return Err(qualification_writer_error(
                "admission",
                status
                    .detail
                    .as_deref()
                    .unwrap_or("no usable derived generation is current"),
                status.availability,
            ));
        }
        let store_root = lifecycle.store_root().to_path_buf();
        Ok(Self {
            store_root,
            lifecycle: Some(lifecycle),
            mode: AtomicU8::new(DerivedWriteMode::AdmissionEligible as u8),
            process_hint: Mutex::new(unavailable_diagnostic(
                "no usable derived generation is current",
            )),
            diagnostics: Mutex::new(VecDeque::new()),
            lock_wait_spent: AtomicU64::new(0),
        })
    }

    pub(crate) fn degraded(store_root: impl Into<PathBuf>, detail: &str) -> Self {
        let process_hint = unavailable_diagnostic(detail);
        let coordinator = Self {
            store_root: store_root.into(),
            lifecycle: None,
            mode: AtomicU8::new(DerivedWriteMode::DegradedLoose as u8),
            process_hint: Mutex::new(process_hint.clone()),
            diagnostics: Mutex::new(VecDeque::new()),
            lock_wait_spent: AtomicU64::new(0),
        };
        coordinator.push_diagnostic(process_hint);
        coordinator
    }

    #[cfg(test)]
    pub(crate) fn record_event_once(
        &self,
        event: &ShoreEvent,
        publish: impl FnOnce() -> Result<EventWriteOutcome>,
    ) -> Result<EventWriteOutcome> {
        self.record_event_once_acknowledged(event, publish)
            .map(|ack| ack.outcome)
    }

    pub(crate) fn record_event_once_acknowledged(
        &self,
        event: &ShoreEvent,
        publish: impl FnOnce() -> Result<EventWriteOutcome>,
    ) -> Result<EventWriteAcknowledgement> {
        crate::session::store::capabilities::refuse_progress_store(&self.store_root)?;
        if DerivedWriteMode::load(&self.mode) == DerivedWriteMode::DegradedLoose {
            return self.publish_degraded(publish).map(|outcome| {
                EventWriteAcknowledgement::new(
                    outcome,
                    DerivedWriteAvailabilityV1::Unavailable,
                    None,
                    Vec::new(),
                )
            });
        }
        self.record_event_once_acknowledged_with_hook(
            event,
            |_point| {
                #[cfg(test)]
                tests::run_product_append_hook(_point);
            },
            publish,
            catch_up_after_publication,
        )
    }

    #[cfg(any(test, feature = "longitudinal-counting"))]
    pub(crate) fn record_event_once_for_qualification(
        &self,
        event: &ShoreEvent,
        publish: impl FnOnce() -> Result<EventWriteOutcome>,
    ) -> Result<EventWriteOutcome> {
        if DerivedWriteMode::load(&self.mode) == DerivedWriteMode::DegradedLoose {
            return Err(ShoreError::Message(format!(
                "qualification governed write refused before authoritative publication: {}",
                self.process_hint
                    .lock()
                    .expect("derived process hint lock poisoned")
                    .message
            )));
        }
        let lifecycle = self
            .lifecycle
            .as_ref()
            .expect("governed derived writes retain their admitted lifecycle");
        #[cfg(any(test, feature = "longitudinal-counting"))]
        let admission_phase = enter_derived_access_phase_v1(Phase::GovernedWriteAdmission);
        let (writer_lock, current) = self.qualification_current_with_retry(lifecycle)?;
        #[cfg(any(test, feature = "longitudinal-counting"))]
        drop(admission_phase);
        let outcome = self.record_admitted_event_once_with_hook(
            event,
            |_| {},
            publish,
            catch_up_after_publication,
            writer_lock,
            current,
        )?;
        if DerivedWriteMode::load(&self.mode) == DerivedWriteMode::DegradedLoose {
            return Err(ShoreError::Message(format!(
                "qualification governed write failed after authoritative publication: {}",
                self.process_hint
                    .lock()
                    .expect("derived process hint lock poisoned")
                    .message
            )));
        }
        Ok(outcome.outcome)
    }

    #[cfg(test)]
    fn record_event_once_with_hook(
        &self,
        event: &ShoreEvent,
        hook: impl FnMut(AppendCrashPoint),
        publish: impl FnOnce() -> Result<EventWriteOutcome>,
        catch_up: impl FnOnce(&super::service::DerivedAccessService) -> std::result::Result<(), String>,
    ) -> Result<EventWriteOutcome> {
        self.record_event_once_acknowledged_with_hook(event, hook, publish, catch_up)
            .map(|ack| ack.outcome)
    }

    fn record_event_once_acknowledged_with_hook(
        &self,
        event: &ShoreEvent,
        hook: impl FnMut(AppendCrashPoint),
        publish: impl FnOnce() -> Result<EventWriteOutcome>,
        catch_up: impl FnOnce(&super::service::DerivedAccessService) -> std::result::Result<(), String>,
    ) -> Result<EventWriteAcknowledgement> {
        #[cfg(any(test, feature = "longitudinal-counting"))]
        let admission_phase = enter_derived_access_phase_v1(Phase::GovernedWriteAdmission);
        let lifecycle = self
            .lifecycle
            .as_ref()
            .expect("governed derived writes retain their admitted lifecycle");
        let writer_lock = match self.acquire_writer_lock(LOCK_WAIT_BUDGET - ADMISSION_RESERVE) {
            Ok(lock) => lock,
            Err(WriterLockError::Busy) => {
                #[cfg(any(test, feature = "longitudinal-counting"))]
                drop(admission_phase);
                return self.publish_deferred(event, publish, catch_up);
            }
            Err(error) => {
                let diagnostic = self.record_unavailable(&error.to_string());
                return self.publish_unavailable(publish, diagnostic);
            }
        };
        let current = match lifecycle.open_current_for_write_locked(&writer_lock) {
            Ok(Some(current)) => current,
            Ok(None) => {
                drop(writer_lock);
                let diagnostic = self.record_unavailable("no usable derived generation is current");
                return self.publish_unavailable(publish, diagnostic);
            }
            Err(error) => {
                drop(writer_lock);
                let diagnostic = self.record_unavailable(&error.to_string());
                return self.publish_unavailable(publish, diagnostic);
            }
        };
        #[cfg(any(test, feature = "longitudinal-counting"))]
        drop(admission_phase);
        self.record_admitted_event_once_with_hook(
            event,
            hook,
            publish,
            catch_up,
            writer_lock,
            current,
        )
    }

    fn record_admitted_event_once_with_hook(
        &self,
        event: &ShoreEvent,
        hook: impl FnMut(AppendCrashPoint),
        publish: impl FnOnce() -> Result<EventWriteOutcome>,
        catch_up: impl FnOnce(&super::service::DerivedAccessService) -> std::result::Result<(), String>,
        writer_lock: StoreWriterLock,
        current: super::lifecycle::CurrentGeneration,
    ) -> Result<EventWriteAcknowledgement> {
        let publication = Cell::new(None);
        let attempt_token = next_attempt_token(event);
        #[cfg(any(test, feature = "longitudinal-counting"))]
        let truth_phase = enter_derived_access_phase_v1(Phase::GovernedWriteTruth);
        let mut publish = Some(publish);
        let append = current.service().append_event_with_publisher_locked(
            event,
            &attempt_token,
            &writer_lock,
            hook,
            || {
                let publish = publish
                    .take()
                    .expect("authoritative publisher is invoked at most once");
                let outcome = publish()?;
                publication.set(Some(outcome));
                Ok(outcome)
            },
        );
        #[cfg(any(test, feature = "longitudinal-counting"))]
        drop(truth_phase);

        let resolution = match append {
            Ok(resolution) => resolution,
            Err(error) => {
                if let Some(outcome) = publication.get() {
                    drop(current);
                    let diagnostic = self.degrade_locked(
                        "derived_access_receipt_finalization_failed",
                        &error.to_string(),
                        &writer_lock,
                    );
                    drop(writer_lock);
                    self.enter_degraded(diagnostic.clone());
                    enqueue_process_diagnostic(diagnostic.clone());
                    return Ok(EventWriteAcknowledgement::new(
                        outcome,
                        DerivedWriteAvailabilityV1::Unavailable,
                        None,
                        vec![diagnostic.into()],
                    ));
                }
                if let Some(publish) = publish.take() {
                    drop(current);
                    let quarantine = self.degrade_locked(
                        "derived_access_generation_unavailable",
                        &error.to_string(),
                        &writer_lock,
                    );
                    drop(writer_lock);
                    let diagnostic = unavailable_diagnostic(&quarantine.message);
                    self.enter_degraded(diagnostic.clone());
                    return self.publish_unavailable(publish, diagnostic);
                }
                return Err(ShoreError::Message(error.to_string()));
            }
        };
        let (outcome, cursor) = match resolution {
            AppendResolution::Created(cursor) => (EventWriteOutcome::Created, cursor),
            AppendResolution::Existing(cursor) => (
                publication.get().unwrap_or(EventWriteOutcome::Existing),
                cursor,
            ),
            AppendResolution::Conflict(_) => {
                return Err(ShoreError::Message(format!(
                    "event conflict for idempotency key {}",
                    event.idempotency_key
                )));
            }
        };
        let token = DerivedVisibilityTokenV1 {
            generation_id: current.generation_id().to_owned(),
            epoch: cursor.epoch,
            head_sequence: cursor.sequence,
        };
        drop(writer_lock);

        #[cfg(any(test, feature = "longitudinal-counting"))]
        let catch_up_phase = enter_derived_access_phase_v1(Phase::GovernedWriteCatchUp);
        let catch_up_lock = match StoreWriterLock::try_acquire(&self.store_root) {
            Ok(lock) => lock,
            Err(error) => {
                drop(current);
                let diagnostic = self.record_catch_up_pending(&error.to_string());
                return Ok(EventWriteAcknowledgement::new(
                    outcome,
                    DerivedWriteAvailabilityV1::CatchingUp,
                    Some(token),
                    vec![diagnostic.into()],
                ));
            }
        };
        let mut acknowledgement = EventWriteAcknowledgement::new(
            outcome,
            DerivedWriteAvailabilityV1::Current,
            Some(token.clone()),
            Vec::new(),
        );
        if let Err(error) = catch_up(current.service()) {
            drop(catch_up_lock);
            drop(current);
            let diagnostic = self.record_catch_up_pending(&error);
            acknowledgement = EventWriteAcknowledgement::new(
                outcome,
                DerivedWriteAvailabilityV1::CatchingUp,
                Some(token),
                vec![diagnostic.into()],
            );
        }
        #[cfg(any(test, feature = "longitudinal-counting"))]
        drop(catch_up_phase);
        #[cfg(any(test, feature = "longitudinal-counting"))]
        let response_phase = enter_derived_access_phase_v1(Phase::GovernedWriteResponse);
        #[cfg(any(test, feature = "longitudinal-counting"))]
        drop(response_phase);
        Ok(acknowledgement)
    }

    /// Acquire the derived writer lock, waiting for a busy holder only while
    /// the coordinator's lifetime wait is below `limit`.
    fn acquire_writer_lock(
        &self,
        limit: Duration,
    ) -> std::result::Result<StoreWriterLock, WriterLockError> {
        loop {
            match StoreWriterLock::try_acquire(&self.store_root) {
                Err(WriterLockError::Busy) => {}
                result => return result,
            }
            let spent = self.lock_wait_spent();
            let available = limit.saturating_sub(spent);
            if available.is_zero() {
                return Err(WriterLockError::Busy);
            }
            #[cfg(test)]
            held_lock_for_test::release_if_waited(spent);
            let waiting = Instant::now();
            thread::sleep(available.min(LOCK_RETRY_INTERVAL));
            let waited = u64::try_from(waiting.elapsed().as_nanos()).unwrap_or(u64::MAX);
            self.lock_wait_spent.fetch_add(waited, Ordering::Relaxed);
        }
    }

    fn lock_wait_spent(&self) -> Duration {
        Duration::from_nanos(self.lock_wait_spent.load(Ordering::Relaxed))
    }

    /// Publish truth while the derived writer lock stays held elsewhere,
    /// retaining a proven receipt, then try to settle it at once. Truth is
    /// published at most once; when the receipt cannot be proven the write
    /// degrades exactly as an unadmitted loose publication does.
    fn publish_deferred(
        &self,
        event: &ShoreEvent,
        publish: impl FnOnce() -> Result<EventWriteOutcome>,
        catch_up: impl FnOnce(&super::service::DerivedAccessService) -> std::result::Result<(), String>,
    ) -> Result<EventWriteAcknowledgement> {
        let lifecycle = self
            .lifecycle
            .as_ref()
            .expect("governed derived writes retain their admitted lifecycle");
        let attempt_token = next_attempt_token(event);
        let publication = Cell::new(None);
        let publish_error = RefCell::new(None);
        let mut publish = Some(publish);
        let deferred = lifecycle.publish_deferred_for_write(event, &attempt_token, || {
            let publish = publish
                .take()
                .expect("authoritative publisher is invoked at most once");
            publish()
                .inspect(|outcome| publication.set(Some(*outcome)))
                .map_err(|error| {
                    let message = error.to_string();
                    *publish_error.borrow_mut() = Some(error);
                    ShoreError::Message(message)
                })
        });
        let busy = WriterLockError::Busy.to_string();
        let write = match deferred {
            Ok(write) => write,
            Err(error) => {
                if let Some(error) = publish_error.into_inner() {
                    return Err(error);
                }
                let diagnostic = self.record_unavailable(&format!(
                    "{busy}; derived receipt could not be deferred: {error}"
                ));
                return match (publication.get(), publish) {
                    (None, Some(publish)) => self.publish_unavailable(publish, diagnostic),
                    (outcome, _) => {
                        let outcome = outcome.expect("a consumed publisher reported its outcome");
                        self.publish_unavailable(|| Ok(outcome), diagnostic)
                    }
                };
            }
        };
        let outcome = publication
            .get()
            .expect("a deferred write reported its publication outcome");
        let (cursor, created) = match &write.publication {
            DeferredPublication::Created(deferred) => (deferred.receipt.cursor, true),
            DeferredPublication::Existing(cursor) => (*cursor, false),
        };
        match self.settle_deferred_receipts(lifecycle, LOCK_WAIT_BUDGET) {
            Ok((writer_lock, current)) => {
                // Only the generation the receipt was proven against can hold
                // it. A replacement reports its own head instead.
                let head = if current.generation_id() == write.generation_id {
                    cursor
                } else {
                    current.authority_head()
                };
                let token = DerivedVisibilityTokenV1 {
                    generation_id: current.generation_id().to_owned(),
                    epoch: head.epoch,
                    head_sequence: head.sequence,
                };
                let caught_up = catch_up(current.service());
                drop(writer_lock);
                drop(current);
                let (availability, diagnostics) = match caught_up {
                    Ok(()) => (DerivedWriteAvailabilityV1::Current, Vec::new()),
                    Err(error) => (
                        DerivedWriteAvailabilityV1::CatchingUp,
                        vec![self.record_catch_up_pending(&error).into()],
                    ),
                };
                Ok(EventWriteAcknowledgement::new(
                    outcome,
                    availability,
                    Some(token),
                    diagnostics,
                ))
            }
            Err(SettlementError::Busy) => {
                let diagnostic = if created || deferred::has_pending(&self.store_root) {
                    deferred_receipt_diagnostic(cursor.sequence)
                } else {
                    unavailable_diagnostic(&busy)
                };
                self.push_diagnostic(diagnostic.clone());
                Ok(EventWriteAcknowledgement::new(
                    outcome,
                    DerivedWriteAvailabilityV1::Unavailable,
                    None,
                    vec![diagnostic.into()],
                ))
            }
            Err(SettlementError::Failed(detail)) => {
                let diagnostic = self.record_unavailable(&detail);
                self.publish_unavailable(|| Ok(outcome), diagnostic)
            }
        }
    }

    /// Take the writer lock within `limit` and open the current generation,
    /// which settles every receipt this process retained for it.
    fn settle_deferred_receipts(
        &self,
        lifecycle: &DerivedAccessLifecycle,
        limit: Duration,
    ) -> std::result::Result<(StoreWriterLock, super::lifecycle::CurrentGeneration), SettlementError>
    {
        let writer_lock = self
            .acquire_writer_lock(limit)
            .map_err(|error| match error {
                WriterLockError::Busy => SettlementError::Busy,
                error => SettlementError::Failed(error.to_string()),
            })?;
        match lifecycle.open_current_for_write_locked(&writer_lock) {
            Ok(Some(current)) => Ok((writer_lock, current)),
            Ok(None) => Err(SettlementError::Failed(
                "no usable derived generation is current".to_owned(),
            )),
            Err(error) => Err(SettlementError::Failed(error.to_string())),
        }
    }

    #[cfg(any(test, feature = "longitudinal-counting"))]
    fn qualification_current_with_retry(
        &self,
        lifecycle: &DerivedAccessLifecycle,
    ) -> Result<(StoreWriterLock, super::lifecycle::CurrentGeneration)> {
        let mut last_detail = "no usable derived generation is current".to_owned();
        let mut last_availability = DerivedAccessAvailability::Unavailable;
        for attempt in 0..QUALIFICATION_WRITER_ATTEMPTS {
            match StoreWriterLock::try_acquire(&self.store_root) {
                Ok(writer_lock) => match lifecycle.open_current_for_write_locked(&writer_lock) {
                    Ok(Some(current)) => return Ok((writer_lock, current)),
                    Ok(None) => {
                        last_detail = "no usable derived generation is current".to_owned();
                    }
                    Err(error) => last_detail = error.to_string(),
                },
                Err(error) => last_detail = error.to_string(),
            }
            let status = lifecycle
                .status_read_only()
                .map_err(|error| ShoreError::Message(error.to_string()))?;
            last_availability = status.availability;
            if !matches!(
                status.availability,
                DerivedAccessAvailability::Current | DerivedAccessAvailability::CatchingUp
            ) {
                return Err(qualification_writer_error(
                    "pre-publication generation open",
                    &last_detail,
                    status.availability,
                ));
            }
            if attempt + 1 < QUALIFICATION_WRITER_ATTEMPTS {
                thread::sleep(QUALIFICATION_WRITER_RETRY_INTERVAL);
            }
        }
        Err(qualification_writer_error(
            "pre-publication generation open",
            &last_detail,
            last_availability,
        ))
    }

    #[cfg(test)]
    fn record_event_once_with_forced_post_truth_interruption(
        &self,
        event: &ShoreEvent,
        publish: impl FnOnce() -> Result<EventWriteOutcome>,
    ) -> Result<EventWriteOutcome> {
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.record_event_once_with_hook(
                event,
                |point| {
                    if point == AppendCrashPoint::AfterEventPublication {
                        panic!("forced post-truth interruption");
                    }
                },
                publish,
                catch_up_after_publication,
            )
        }));
        match interrupted {
            Ok(result) => result,
            Err(_) => {
                let detail = "derived writer interrupted after authoritative truth publication";
                let diagnostic = self.degrade("derived_access_receipt_finalization_failed", detail);
                self.enter_degraded(diagnostic.clone());
                enqueue_process_diagnostic(diagnostic);
                Ok(EventWriteOutcome::Created)
            }
        }
    }

    pub(crate) fn take_diagnostics(&self) -> Vec<DerivedWriteDiagnostic> {
        self.diagnostics
            .lock()
            .expect("derived write diagnostic lock poisoned")
            .drain(..)
            .collect()
    }

    fn degrade_locked(
        &self,
        code: &'static str,
        detail: &str,
        writer_lock: &StoreWriterLock,
    ) -> DerivedWriteDiagnostic {
        let quarantine = self
            .lifecycle
            .as_ref()
            .expect("governed derived writes retain their admitted lifecycle")
            .quarantine_current_locked(detail, writer_lock)
            .map(|path| format!("derived state quarantined at {}", path.display()))
            .unwrap_or_else(|error| format!("derived quarantine also failed: {error}"));
        diagnostic(code, detail, &quarantine)
    }

    fn degrade(&self, code: &'static str, detail: &str) -> DerivedWriteDiagnostic {
        let quarantine = self
            .lifecycle
            .as_ref()
            .expect("governed derived writes retain their admitted lifecycle")
            .quarantine_current(detail)
            .map(|path| format!("derived state quarantined at {}", path.display()))
            .unwrap_or_else(|error| format!("derived quarantine also failed: {error}"));
        diagnostic(code, detail, &quarantine)
    }

    fn push_diagnostic(&self, diagnostic: DerivedWriteDiagnostic) {
        tracing::warn!(
            code = diagnostic.code,
            message = diagnostic.message,
            "derived_write_diagnostic"
        );
        let mut diagnostics = self
            .diagnostics
            .lock()
            .expect("derived write diagnostic lock poisoned");
        push_bounded_diagnostic(&mut diagnostics, diagnostic);
    }

    fn publish_degraded(
        &self,
        publish: impl FnOnce() -> Result<EventWriteOutcome>,
    ) -> Result<EventWriteOutcome> {
        let outcome = publish();
        if outcome.is_ok() {
            let process_hint = self
                .process_hint
                .lock()
                .expect("derived process hint lock poisoned")
                .clone();
            enqueue_unavailable_process_hint(&self.store_root, process_hint);
        }
        outcome
    }

    fn enter_degraded(&self, diagnostic: DerivedWriteDiagnostic) {
        self.mode
            .store(DerivedWriteMode::DegradedLoose as u8, Ordering::Release);
        *self
            .process_hint
            .lock()
            .expect("derived process hint lock poisoned") = diagnostic.clone();
        self.push_diagnostic(diagnostic);
    }

    fn publish_unavailable(
        &self,
        publish: impl FnOnce() -> Result<EventWriteOutcome>,
        diagnostic: DerivedWriteDiagnostic,
    ) -> Result<EventWriteAcknowledgement> {
        self.publish_degraded(publish).map(|outcome| {
            EventWriteAcknowledgement::new(
                outcome,
                DerivedWriteAvailabilityV1::Unavailable,
                None,
                vec![diagnostic.into()],
            )
        })
    }

    fn record_unavailable(&self, detail: &str) -> DerivedWriteDiagnostic {
        let diagnostic = unavailable_diagnostic(detail);
        self.enter_degraded(diagnostic.clone());
        diagnostic
    }

    fn record_catch_up_pending(&self, detail: &str) -> DerivedWriteDiagnostic {
        let diagnostic = diagnostic(
            "derived_access_projection_catch_up_deferred",
            detail,
            "derived generation remains published as CatchingUp",
        );
        self.push_diagnostic(diagnostic.clone());
        enqueue_process_diagnostic(diagnostic.clone());
        diagnostic
    }
}

/// Why receipts were not settled: the writer lock stayed busy, so they are
/// still retained, or the generation could not admit them.
enum SettlementError {
    Busy,
    Failed(String),
}

impl Drop for DerivedWriteCoordinator {
    /// A single-command process has no later append, so its coordinator waits up
    /// to [`DROP_WAIT_BUDGET`] to settle receipts that are still deferred. The
    /// operator advisory is raised only when they stay unsettled.
    fn drop(&mut self) {
        if thread::panicking() || !deferred::has_pending(&self.store_root) {
            return;
        }
        let Some(lifecycle) = self.lifecycle.as_ref() else {
            return;
        };
        let limit = self.lock_wait_spent() + DROP_WAIT_BUDGET;
        let detail = match self.settle_deferred_receipts(lifecycle, limit) {
            Ok((_writer_lock, current)) => {
                // Projection lag is ordinary catch-up work for the next holder.
                if let Err(error) = catch_up_after_publication(current.service()) {
                    tracing::debug!(error, "derived_write_drop_catch_up_deferred");
                }
                return;
            }
            Err(SettlementError::Busy) => format!(
                "{}; derived receipts were still unsettled when this writer closed",
                WriterLockError::Busy
            ),
            Err(SettlementError::Failed(detail)) => detail,
        };
        tracing::warn!(detail, "derived_write_deferred_receipts_unsettled_at_drop");
        enqueue_unavailable_process_hint(&self.store_root, unavailable_diagnostic(&detail));
    }
}

/// A derived writer lock that the waiting thread itself releases, so a test of
/// a bounded wait does not depend on how two threads are scheduled.
#[cfg(test)]
pub(crate) mod held_lock_for_test {
    use std::cell::RefCell;
    use std::time::Duration;

    use super::StoreWriterLock;

    thread_local! {
        static HELD: RefCell<Option<(StoreWriterLock, Duration)>> = const { RefCell::new(None) };
    }

    /// Hold `lock` until a coordinator on this thread is about to wait for it
    /// after having already waited at least `waited`.
    pub(crate) fn hold_until_waited(lock: StoreWriterLock, waited: Duration) {
        HELD.set(Some((lock, waited)));
    }

    pub(super) fn release_if_waited(spent: Duration) {
        HELD.with_borrow_mut(|held| {
            if held.as_ref().is_some_and(|(_, waited)| spent >= *waited) {
                *held = None;
            }
        });
    }
}

pub(crate) fn take_process_diagnostics() -> Vec<DerivedWriteDiagnostic> {
    PROCESS_DIAGNOSTICS
        .get_or_init(|| Mutex::new(VecDeque::new()))
        .lock()
        .expect("derived process diagnostic lock poisoned")
        .drain(..)
        .collect()
}

fn enqueue_unavailable_process_hint(
    store_root: &std::path::Path,
    diagnostic: DerivedWriteDiagnostic,
) {
    if !claim_unavailable_hint(store_root) {
        return;
    }
    enqueue_process_diagnostic(diagnostic);
}

fn enqueue_process_diagnostic(diagnostic: DerivedWriteDiagnostic) {
    let mut diagnostics = PROCESS_DIAGNOSTICS
        .get_or_init(|| Mutex::new(VecDeque::new()))
        .lock()
        .expect("derived process diagnostic lock poisoned");
    push_bounded_diagnostic(&mut diagnostics, diagnostic);
}

fn push_bounded_diagnostic(
    diagnostics: &mut VecDeque<DerivedWriteDiagnostic>,
    diagnostic: DerivedWriteDiagnostic,
) {
    if diagnostics.len() == MAX_DIAGNOSTICS {
        diagnostics.pop_front();
    }
    diagnostics.push_back(diagnostic);
}

fn catch_up_after_publication(
    service: &super::service::DerivedAccessService,
) -> std::result::Result<(), String> {
    let mut last_error = None;
    for _ in 0..8 {
        match service.catch_up_to_head(512) {
            Ok(_) => return Ok(()),
            Err(error) => {
                let caught_up = service
                    .locator_checkpoint()
                    .and_then(|checkpoint| {
                        service.truth_head().map(|head| checkpoint == head.cursor)
                    })
                    .unwrap_or(false);
                if caught_up {
                    return Ok(());
                }
                last_error = Some(error.to_string());
                std::thread::yield_now();
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "derived catch-up did not run".to_owned()))
}

#[cfg(any(test, feature = "longitudinal-counting"))]
fn qualification_writer_error(
    boundary: &str,
    detail: &str,
    availability: DerivedAccessAvailability,
) -> ShoreError {
    ShoreError::Message(format!(
        "qualification governed writer {boundary} failed before authoritative publication: \
         {detail}; derived generation is {availability:?}"
    ))
}

fn next_attempt_token(event: &ShoreEvent) -> String {
    format!(
        "product:{}:{}:{}",
        std::process::id(),
        ATTEMPT_SEQUENCE.fetch_add(1, Ordering::Relaxed),
        event.event_id.as_str()
    )
}

fn diagnostic(code: &'static str, detail: &str, quarantine: &str) -> DerivedWriteDiagnostic {
    let message = format!("{detail}; {quarantine}");
    DerivedWriteDiagnostic {
        code,
        message: truncate_utf8(&message, MAX_DIAGNOSTIC_MESSAGE_BYTES),
    }
}

fn deferred_receipt_diagnostic(sequence: u64) -> DerivedWriteDiagnostic {
    DerivedWriteDiagnostic {
        code: DEFERRED_RECEIPT_DIAGNOSTIC_CODE,
        message: format!(
            "{}; the authoritative record is durable and its derived receipt (sequence {sequence}) \
             awaits settlement by this process; run `pointbreak store derived status` to confirm \
             the generation is current",
            WriterLockError::Busy
        ),
    }
}

fn unavailable_diagnostic(detail: &str) -> DerivedWriteDiagnostic {
    const PREFIX: &str = "derived acceleration is unavailable (";
    let action = format!("); {RECOVERY_ACTION}");
    let detail = truncate_utf8(
        detail,
        MAX_DIAGNOSTIC_MESSAGE_BYTES - PREFIX.len() - action.len(),
    );
    let message = format!("{PREFIX}{detail}{action}");
    DerivedWriteDiagnostic {
        code: "derived_access_generation_unavailable",
        message: truncate_utf8(&message, MAX_DIAGNOSTIC_MESSAGE_BYTES),
    }
}

/// Observe the retained process-local diagnostics without draining them, for
/// status documents that report but do not consume them.
pub(crate) fn peek_process_diagnostics() -> Vec<DerivedWriteDiagnostic> {
    PROCESS_DIAGNOSTICS
        .get_or_init(|| Mutex::new(VecDeque::new()))
        .lock()
        .expect("derived process diagnostic lock poisoned")
        .iter()
        .cloned()
        .collect()
}

fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut boundary = max_bytes;
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    value[..boundary].to_owned()
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::{Mutex, mpsc};
    use std::thread;
    use std::time::Duration;

    use rusqlite::{Connection, OpenFlags};
    use tempfile::TempDir;

    use super::{
        AppendCrashPoint, DEFERRED_RECEIPT_DIAGNOSTIC_CODE, DROP_WAIT_BUDGET,
        DerivedWriteCoordinator, DerivedWriteMode, LOCK_WAIT_BUDGET, StoreWriterLock,
        catch_up_after_publication, deferred, held_lock_for_test,
    };
    use crate::bench_support::longitudinal::{
        LongitudinalCountingScopeV1, LongitudinalDerivedAccessPhaseOwnershipV1,
        LongitudinalDerivedAccessPhaseV1,
    };
    use crate::canonical_hash::sha256_json_prefixed;
    use crate::crypto::SignerId;
    use crate::model::JournalId;
    use crate::session::derived_access::cursor::TruthCursor;
    use crate::session::derived_access::history::{
        CurrentRead, DerivedHistoryAccess, DerivedHistoryAvailability, DerivedHistoryMode,
        DerivedHistoryStatus,
    };
    use crate::session::derived_access::lifecycle::{
        DerivedAccessLifecycle, LifecycleControl, LifecycleError,
    };
    use crate::session::derived_access::product_contract::{
        DerivedAccessAvailability, DerivedAccessProfile,
    };
    use crate::session::derived_access::semantic::change::{
        ReaderProjectionCheckpointV1, reader_projection_checkpoint_sha256_v1,
    };
    use crate::session::derived_access::sqlite::{CursorLedgerIdentity, SqliteCursorLedger};
    use crate::session::event::{
        EventSignature, EventTarget, EventType, ReviewInitializedPayload, ShoreEvent, Writer,
    };
    use crate::session::store::backend::StoreBackend;
    use crate::session::store::bundle::import_store_bundle_into_with_verification;
    use crate::session::store::capabilities::{
        AUTHORITY_CURSOR_SCHEMA_V2, CapabilityFixtureState, inspect_journal_records,
        write_capability_fixture_for_test,
    };
    use crate::session::store::resolution::{
        event_store_for_explicit_target, opaque_path_identity,
    };
    use crate::session::{
        AuthorityCursorV2, EventStore, EventVerificationPolicy, EventWriteOutcome, TrustSet,
    };
    use crate::test_timing::{HANG_GUARD, spawn_bounded};

    type ProductAppendHook = Box<dyn FnMut(AppendCrashPoint)>;

    thread_local! {
        static PRODUCT_APPEND_HOOK: std::cell::RefCell<Option<ProductAppendHook>> =
            const { std::cell::RefCell::new(None) };
    }

    struct ProductAppendHookGuard;

    impl ProductAppendHookGuard {
        fn install(hook: impl FnMut(AppendCrashPoint) + 'static) -> Self {
            PRODUCT_APPEND_HOOK.with(|slot| {
                assert!(slot.borrow().is_none(), "one scoped hook per writer thread");
                *slot.borrow_mut() = Some(Box::new(hook));
            });
            Self
        }
    }

    impl Drop for ProductAppendHookGuard {
        fn drop(&mut self) {
            PRODUCT_APPEND_HOOK.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }

    pub(super) fn run_product_append_hook(point: AppendCrashPoint) {
        PRODUCT_APPEND_HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().as_mut() {
                hook(point);
            }
        });
    }

    fn product_store(root: &std::path::Path) -> EventStore {
        event_store_for_explicit_target(root, DerivedAccessProfile::SqliteWalBodylessV1).unwrap()
    }

    fn current_cursor(lifecycle: &DerivedAccessLifecycle) -> super::super::cursor::TruthCursor {
        lifecycle
            .open_current()
            .unwrap()
            .unwrap()
            .service()
            .truth_head()
            .unwrap()
            .cursor
    }

    #[test]
    fn progress_fence_refuses_degraded_coordinator_before_publish() {
        let root = tempfile::tempdir().unwrap();
        let coordinator = DerivedWriteCoordinator::degraded(root.path(), "test");
        std::fs::create_dir(root.path().join("append-progress")).unwrap();
        let error = coordinator
            .record_event_once_acknowledged(&event(1), || {
                panic!("enrolled data reached legacy publication")
            })
            .unwrap_err();
        assert!(error.to_string().contains("progress_reader_unavailable"));
    }

    #[test]
    fn constructor_overlap_re_admits_at_product_publication() {
        use crate::session::DerivedWriteAvailabilityV1::Current;
        for change_aware in [false, true] {
            let (root, _backend, lifecycle) = ready_change_lifecycle();
            let before = current_cursor(&lifecycle);
            let held = StoreWriterLock::acquire(root.path()).unwrap();
            let store = product_store(root.path());
            let construction_diagnostics = store.take_write_diagnostics();
            drop(held);
            let appended = event(10);
            for expected in [EventWriteOutcome::Created, EventWriteOutcome::Existing] {
                let ack = if change_aware {
                    store.record_change_event_once_acknowledged(&appended)
                } else {
                    store.record_event_once_acknowledged(&appended)
                }
                .unwrap();
                assert_eq!(ack.outcome, expected);
                assert_eq!(ack.derived.availability, Current);
                let token = ack.derived.token.unwrap();
                assert_eq!(token.epoch, before.epoch);
                assert_eq!(token.head_sequence, before.sequence + 1);
            }
            assert!(construction_diagnostics.is_empty());
            assert_eq!(current_cursor(&lifecycle).sequence, before.sequence + 1);
            assert_eq!(
                EventStore::open(root.path())
                    .read_stored_event(&appended.idempotency_key)
                    .unwrap(),
                appended
            );
        }
    }

    #[test]
    fn two_product_writers_constructor_overlap_keeps_current() {
        use crate::session::DerivedWriteAvailabilityV1::Current;
        let (root, _backend, lifecycle) = ready_change_lifecycle();
        let before = current_cursor(&lifecycle);
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let first_root = root.path().to_path_buf();
        let first = spawn_bounded(move || {
            let _hook = ProductAppendHookGuard::install(move |point| {
                if point == AppendCrashPoint::AfterIntentCommit {
                    held_tx.send(()).unwrap();
                    release_rx.recv_timeout(HANG_GUARD).unwrap();
                }
            });
            product_store(&first_root)
                .record_change_event_once_acknowledged(&event(11))
                .unwrap()
        });
        held_rx
            .recv_timeout(HANG_GUARD)
            .expect("the first append did not reach its intent commit");
        let (constructed_tx, constructed_rx) = mpsc::channel();
        let (publish_tx, publish_rx) = mpsc::channel();
        let second_root = root.path().to_path_buf();
        let second = spawn_bounded(move || {
            let store = product_store(&second_root);
            constructed_tx.send(()).unwrap();
            publish_rx.recv_timeout(HANG_GUARD).unwrap();
            store
                .record_change_event_once_acknowledged(&event(12))
                .unwrap()
        });
        constructed_rx
            .recv_timeout(HANG_GUARD)
            .expect("the second product store was not constructed");
        release_tx.send(()).unwrap();
        let first_ack = first.wait("the first append did not finish after release");
        publish_tx.send(()).unwrap();
        let second_ack = second.wait("the second append did not finish after release");
        for (offset, ack) in [(1, first_ack), (2, second_ack)] {
            assert_eq!(ack.outcome, EventWriteOutcome::Created);
            assert_eq!(ack.derived.availability, Current);
            assert_eq!(
                ack.derived.token.unwrap().head_sequence,
                before.sequence + offset
            );
        }
        assert_eq!(current_cursor(&lifecycle).sequence, before.sequence + 2);
        for index in [11, 12] {
            let appended = event(index);
            assert_eq!(
                EventStore::open(root.path())
                    .read_stored_event(&appended.idempotency_key)
                    .unwrap(),
                appended
            );
        }
    }

    #[test]
    fn product_constructor_defers_missing_generation_until_publication() {
        use crate::session::DerivedWriteAvailabilityV1::Current;
        let root = TempDir::new().unwrap();
        let backend = StoreBackend::Local(root.path().to_path_buf());
        write_capability_fixture_for_test(backend.journal().as_ref(), CapabilityFixtureState::L2)
            .unwrap();
        let store = product_store(root.path());
        let lifecycle = active_product_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let ack = store
            .record_change_event_once_acknowledged(&event(13))
            .unwrap();
        assert_eq!(ack.outcome, EventWriteOutcome::Created);
        assert_eq!(ack.derived.availability, Current);
        assert!(store.take_write_diagnostics().is_empty());
    }

    #[test]
    fn product_publication_refuses_unreceipted_authority_after_construction() {
        let (root, _backend, lifecycle) = ready_change_lifecycle();
        let store = product_store(root.path());
        let truth = EventStore::open(root.path());
        truth.record_event_once(&event(16)).unwrap();

        let ack = store
            .record_change_event_once_acknowledged(&event(17))
            .unwrap();
        assert_eq!(ack.outcome, EventWriteOutcome::Created);
        assert_eq!(
            ack.derived.availability,
            crate::session::DerivedWriteAvailabilityV1::Unavailable
        );
        assert!(ack.derived.token.is_none());
        for index in [16, 17] {
            assert_eq!(
                truth
                    .read_stored_event(&event(index).idempotency_key)
                    .unwrap(),
                event(index)
            );
        }
        assert_eq!(
            lifecycle.status_read_only().unwrap().availability,
            DerivedAccessAvailability::RebuildRequired
        );
    }

    #[test]
    fn product_restart_preserves_compatible_intent_and_reply_loss_outcomes() {
        use crate::session::DerivedWriteAvailabilityV1::Current;
        for point in [
            AppendCrashPoint::AfterIntentCommit,
            AppendCrashPoint::AfterHeadBeforeIntentRetirement,
        ] {
            let (root, _backend, lifecycle) = ready_change_lifecycle();
            let before = current_cursor(&lifecycle);
            let writer_root = root.path().to_path_buf();
            assert!(
                thread::spawn(move || {
                    let _hook = ProductAppendHookGuard::install(move |observed| {
                        assert_ne!(observed, point, "interrupt actual product append");
                    });
                    product_store(&writer_root)
                        .record_change_event_once_acknowledged(&event(14))
                        .unwrap();
                })
                .join()
                .is_err()
            );
            let expected = if point == AppendCrashPoint::AfterIntentCommit {
                EventWriteOutcome::Created
            } else {
                EventWriteOutcome::Existing
            };
            let ack = product_store(root.path())
                .record_change_event_once_acknowledged(&event(14))
                .unwrap();
            assert_eq!(ack.outcome, expected);
            assert_eq!(ack.derived.availability, Current);
            assert_eq!(
                ack.derived.token.unwrap().head_sequence,
                before.sequence + 1
            );
            // Discard the successful reply, then retry through a new product handle.
            let retry = product_store(root.path())
                .record_change_event_once_acknowledged(&event(14))
                .unwrap();
            assert_eq!(retry.outcome, EventWriteOutcome::Existing);
            assert_eq!(retry.derived.availability, Current);
            assert_eq!(current_cursor(&lifecycle).sequence, before.sequence + 1);
        }
    }

    #[test]
    fn product_restart_before_receipt_preserves_unavailable_existing_outcome() {
        use crate::session::DerivedWriteAvailabilityV1::Unavailable;
        let (root, _backend, lifecycle) = ready_change_lifecycle();
        let before = current_cursor(&lifecycle);
        let writer_root = root.path().to_path_buf();
        assert!(
            thread::spawn(move || {
                let _hook = ProductAppendHookGuard::install(|point| {
                    assert_ne!(
                        point,
                        AppendCrashPoint::AfterEventPublication,
                        "interrupt before receipt"
                    );
                });
                product_store(&writer_root)
                    .record_change_event_once_acknowledged(&event(15))
                    .unwrap();
            })
            .join()
            .is_err()
        );
        let ack = product_store(root.path())
            .record_change_event_once_acknowledged(&event(15))
            .unwrap();
        assert_eq!(ack.outcome, EventWriteOutcome::Existing);
        assert_eq!(ack.derived.availability, Unavailable);
        assert!(ack.derived.token.is_none());
        assert_eq!(
            EventStore::open(root.path())
                .read_stored_event(&event(15).idempotency_key)
                .unwrap(),
            event(15)
        );
        let connection = current_projection_connection(&lifecycle);
        let head: i64 = connection
            .query_row(
                "SELECT head_sequence FROM cursor_meta WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            u64::try_from(head).unwrap(),
            before.sequence,
            "retry must not invent a receipt/head"
        );
        assert_eq!(
            lifecycle.status_read_only().unwrap().availability,
            DerivedAccessAvailability::RebuildRequired
        );
    }

    #[test]
    fn acknowledged_write_off_and_current_keep_exact_call_coordinates() {
        use crate::session::DerivedWriteAvailabilityV1::{Current, Off};
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        let off = truth.record_event_once_acknowledged(&event(0)).unwrap();
        assert_eq!(off.outcome, EventWriteOutcome::Created);
        assert_eq!(off.derived.availability, Off);
        assert!(off.derived.token.is_none());
        let lifecycle = active_product_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let current = lifecycle.open_current().unwrap().unwrap();
        let generation = current.generation_id().to_owned();
        let cursor = current.service().truth_head().unwrap().cursor;
        drop(current);
        let store = EventStore::open(root.path())
            .with_coordinator(DerivedWriteCoordinator::new(lifecycle).unwrap());
        for expected in [EventWriteOutcome::Created, EventWriteOutcome::Existing] {
            let ack = store.record_event_once_acknowledged(&event(1)).unwrap();
            assert_eq!(ack.outcome, expected);
            assert_eq!(ack.derived.availability, Current);
            let token = ack.derived.token.unwrap();
            assert_eq!(token.generation_id, generation);
            assert_eq!(token.epoch, cursor.epoch);
            assert_eq!(token.head_sequence, cursor.sequence + 1);
            assert!(ack.diagnostics.is_empty());
        }
    }

    #[test]
    fn acknowledged_unavailable_is_not_reattributed_after_degradation() {
        use crate::session::DerivedWriteAvailabilityV1::Unavailable;
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        // No generation was ever built: admission finds nothing usable and
        // the coordinator degrades on its first publication.
        let coordinator = DerivedWriteCoordinator::new(active_product_lifecycle(&root)).unwrap();
        for index in 0..2 {
            let ack = coordinator
                .record_event_once_acknowledged(&event(index), || {
                    truth.record_event_once(&event(index))
                })
                .unwrap();
            assert_eq!(ack.outcome, EventWriteOutcome::Created);
            assert_eq!(ack.derived.availability, Unavailable);
            assert!(ack.derived.token.is_none());
            assert_eq!(ack.diagnostics.len(), usize::from(index == 0));
            if index == 0 {
                assert_eq!(
                    ack.diagnostics[0].code,
                    "derived_access_generation_unavailable"
                );
            }
        }
        assert!(
            !coordinator.take_diagnostics().is_empty(),
            "acknowledgement does not drain compatibility diagnostics"
        );
    }

    /// A busy derived writer lock is not degradation: every deferred append
    /// is acknowledged with its own receipt-deferred diagnostic, the
    /// coordinator stays eligible, and the next admitted append settles the
    /// whole chain before it is receipted itself.
    #[test]
    fn deferred_receipts_chain_and_settle_on_the_next_admission() {
        use crate::session::DerivedWriteAvailabilityV1::{Current, Unavailable};
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        let lifecycle = active_product_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let coordinator = DerivedWriteCoordinator::new(lifecycle.clone()).unwrap();
        let held = StoreWriterLock::acquire(root.path()).unwrap();
        for index in 0..2 {
            let ack = coordinator
                .record_event_once_acknowledged(&event(index), || {
                    truth.record_event_once(&event(index))
                })
                .unwrap();
            assert_eq!(ack.outcome, EventWriteOutcome::Created);
            assert_eq!(ack.derived.availability, Unavailable);
            assert!(ack.derived.token.is_none());
            assert_eq!(ack.diagnostics.len(), 1, "{:?}", ack.diagnostics);
            assert_eq!(ack.diagnostics[0].code, DEFERRED_RECEIPT_DIAGNOSTIC_CODE);
            assert!(
                ack.diagnostics[0]
                    .message
                    .contains("derived-access writer is busy")
            );
        }
        assert_eq!(
            DerivedWriteMode::load(&coordinator.mode),
            DerivedWriteMode::AdmissionEligible
        );
        assert!(deferred::has_pending(root.path()));
        assert_eq!(
            lifecycle.status_read_only().unwrap().availability,
            DerivedAccessAvailability::RebuildRequired,
            "reads stay fail-closed until the receipts are settled"
        );
        drop(held);

        let ack = coordinator
            .record_event_once_acknowledged(&event(2), || truth.record_event_once(&event(2)))
            .unwrap();
        assert_eq!(ack.outcome, EventWriteOutcome::Created);
        assert_eq!(ack.derived.availability, Current, "{:?}", ack.diagnostics);
        assert_eq!(ack.derived.token.unwrap().head_sequence, 3);
        assert!(ack.diagnostics.is_empty());
        assert!(!deferred::has_pending(root.path()));
        assert_eq!(
            lifecycle.status_read_only().unwrap().availability,
            DerivedAccessAvailability::Current
        );
        assert_eq!(
            lifecycle.open_current().unwrap().unwrap().locator_applied(),
            TruthCursor::new(1, 3),
            "settled receipts are projected by the admitted append's catch-up"
        );
        assert_eq!(coordinator.take_diagnostics().len(), 2);
    }

    /// The holder lets go while truth is being published: the same append
    /// settles its own receipt, so no authority gap outlives the call.
    #[test]
    fn a_deferred_append_settles_itself_once_the_lock_is_free() {
        use crate::session::DerivedWriteAvailabilityV1::Current;
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        let lifecycle = active_product_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let coordinator = DerivedWriteCoordinator::new(lifecycle.clone()).unwrap();
        let held = StoreWriterLock::acquire(root.path()).unwrap();
        let ack = coordinator
            .record_event_once_acknowledged(&event(0), || {
                let outcome = truth.record_event_once(&event(0));
                drop(held);
                outcome
            })
            .unwrap();
        assert_eq!(ack.outcome, EventWriteOutcome::Created);
        assert_eq!(ack.derived.availability, Current, "{:?}", ack.diagnostics);
        assert_eq!(ack.derived.token.unwrap().head_sequence, 1);
        assert!(ack.diagnostics.is_empty());
        assert!(!deferred::has_pending(root.path()));
        let current = lifecycle.open_current().unwrap().unwrap();
        assert_eq!(current.authority_head(), TruthCursor::new(1, 1));
        assert_eq!(current.locator_applied(), TruthCursor::new(1, 1));
    }

    /// Retrying an event whose receipt is still deferred is an idempotent
    /// duplicate, not an unprovable publication that would degrade the writer.
    #[test]
    fn retrying_a_deferred_event_while_busy_keeps_the_writer_eligible() {
        use crate::session::DerivedWriteAvailabilityV1::{Current, Unavailable};
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        let lifecycle = active_product_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let coordinator = DerivedWriteCoordinator::new(lifecycle).unwrap();
        let held = StoreWriterLock::acquire(root.path()).unwrap();
        for expected in [EventWriteOutcome::Created, EventWriteOutcome::Existing] {
            let ack = coordinator
                .record_event_once_acknowledged(&event(0), || truth.record_event_once(&event(0)))
                .unwrap();
            assert_eq!(ack.outcome, expected);
            assert_eq!(ack.derived.availability, Unavailable);
            assert_eq!(ack.diagnostics[0].code, DEFERRED_RECEIPT_DIAGNOSTIC_CODE);
        }
        assert_eq!(
            DerivedWriteMode::load(&coordinator.mode),
            DerivedWriteMode::AdmissionEligible
        );
        drop(held);
        let ack = coordinator
            .record_event_once_acknowledged(&event(1), || truth.record_event_once(&event(1)))
            .unwrap();
        assert_eq!(ack.derived.availability, Current, "{:?}", ack.diagnostics);
        assert_eq!(ack.derived.token.unwrap().head_sequence, 2);
        assert_eq!(truth.list_events().unwrap().len(), 2);
    }

    /// Appends share one wait budget, and a closing coordinator gives up on a
    /// lock that is never released.
    #[test]
    fn a_held_lock_costs_a_coordinator_bounded_waits() {
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        let lifecycle = active_product_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let _held = StoreWriterLock::acquire(root.path()).unwrap();
        let coordinator = DerivedWriteCoordinator::new(lifecycle).unwrap();
        let append = |index| {
            coordinator
                .record_event_once_acknowledged(&event(index), || {
                    truth.record_event_once(&event(index))
                })
                .unwrap();
            coordinator.lock_wait_spent()
        };
        let after_first = append(0);
        assert!(after_first >= LOCK_WAIT_BUDGET);
        for index in 1..4 {
            assert_eq!(append(index), after_first, "later appends must not wait");
        }
        let closing = std::time::Instant::now();
        drop(coordinator);
        assert!(closing.elapsed() >= DROP_WAIT_BUDGET);
        assert!(deferred::has_pending(root.path()));
        assert_eq!(truth.list_events().unwrap().len(), 4);
    }

    /// A holder that outlasts the append's whole wait budget still leaves the
    /// closing coordinator time to settle, so a single-command process does not
    /// take its receipt with it.
    #[test]
    fn a_closing_coordinator_outwaits_a_holder_that_exhausted_the_append_budget() {
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        let lifecycle = active_product_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let coordinator = DerivedWriteCoordinator::new(lifecycle.clone()).unwrap();
        held_lock_for_test::hold_until_waited(
            StoreWriterLock::acquire(root.path()).unwrap(),
            LOCK_WAIT_BUDGET * 2,
        );
        let ack = coordinator
            .record_event_once_acknowledged(&event(0), || truth.record_event_once(&event(0)))
            .unwrap();
        assert_eq!(ack.diagnostics[0].code, DEFERRED_RECEIPT_DIAGNOSTIC_CODE);
        drop(coordinator);
        assert!(!deferred::has_pending(root.path()));
        let current = lifecycle.open_current().unwrap().unwrap();
        assert_eq!(current.authority_head(), TruthCursor::new(1, 1));
    }

    /// Retention is bounded. The append past the bound still publishes truth
    /// once, but its gap is reported instead of being hidden.
    #[test]
    fn deferred_receipts_past_the_bound_degrade_without_losing_truth() {
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        let settled = event(0);
        truth.record_event_once(&settled).unwrap();
        let lifecycle = active_product_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let coordinator = DerivedWriteCoordinator::new(lifecycle.clone()).unwrap();
        let held = StoreWriterLock::acquire(root.path()).unwrap();
        let bound = deferred::MAX_DEFERRED_RECEIPTS_PER_STORE;
        for index in 1..=bound + 1 {
            if index > bound {
                // A retry retains nothing, so the full bound must not refuse
                // it, whether its receipt is deferred or already settled.
                for known in [&settled, &event(1)] {
                    let ack = coordinator
                        .record_event_once_acknowledged(known, || truth.record_event_once(known))
                        .unwrap();
                    assert_eq!(ack.outcome, EventWriteOutcome::Existing);
                    assert_eq!(
                        DerivedWriteMode::load(&coordinator.mode),
                        DerivedWriteMode::AdmissionEligible
                    );
                }
            }
            let ack = coordinator
                .record_event_once_acknowledged(&event(index), || {
                    truth.record_event_once(&event(index))
                })
                .unwrap();
            assert_eq!(ack.outcome, EventWriteOutcome::Created);
            let expected = if index <= bound {
                DEFERRED_RECEIPT_DIAGNOSTIC_CODE
            } else {
                "derived_access_generation_unavailable"
            };
            assert_eq!(ack.diagnostics[0].code, expected, "append {index}");
        }
        assert_eq!(
            DerivedWriteMode::load(&coordinator.mode),
            DerivedWriteMode::DegradedLoose
        );
        drop(held);
        drop(coordinator);
        assert_eq!(truth.list_events().unwrap().len(), bound + 2);
        assert_eq!(
            lifecycle.status_read_only().unwrap().availability,
            DerivedAccessAvailability::RebuildRequired
        );
    }

    /// A single-command process drops its coordinator with receipts still
    /// deferred; the drop settles them once the lock is free.
    #[test]
    fn a_dropped_coordinator_settles_its_deferred_receipts() {
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        let lifecycle = active_product_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let coordinator = DerivedWriteCoordinator::new(lifecycle.clone()).unwrap();
        let held = StoreWriterLock::acquire(root.path()).unwrap();
        let ack = coordinator
            .record_event_once_acknowledged(&event(0), || truth.record_event_once(&event(0)))
            .unwrap();
        assert_eq!(ack.diagnostics[0].code, DEFERRED_RECEIPT_DIAGNOSTIC_CODE);
        drop(held);
        drop(coordinator);
        assert!(!deferred::has_pending(root.path()));
        let current = lifecycle.open_current().unwrap().unwrap();
        assert_eq!(current.authority_head(), TruthCursor::new(1, 1));
    }

    /// A foreign carrier created inside the deferred window makes the receipt
    /// unprovable. Truth stays durable and the write degrades exactly as an
    /// unadmitted loose publication did, so the gap is reported, not hidden.
    #[test]
    fn a_foreign_carrier_during_a_deferred_publication_degrades_instead_of_hiding_the_gap() {
        use crate::session::DerivedWriteAvailabilityV1::Unavailable;
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        let lifecycle = active_product_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let coordinator = DerivedWriteCoordinator::new(lifecycle.clone()).unwrap();
        let held = StoreWriterLock::acquire(root.path()).unwrap();
        let ack = coordinator
            .record_event_once_acknowledged(&event(0), || {
                truth.record_event_once(&event(7)).unwrap();
                truth.record_event_once(&event(0))
            })
            .unwrap();
        drop(held);
        assert_eq!(ack.outcome, EventWriteOutcome::Created);
        assert_eq!(ack.derived.availability, Unavailable);
        assert_eq!(ack.diagnostics.len(), 1);
        assert_eq!(
            ack.diagnostics[0].code,
            "derived_access_generation_unavailable"
        );
        assert!(
            ack.diagnostics[0]
                .message
                .contains("derived receipt could not be deferred"),
            "{}",
            ack.diagnostics[0].message
        );
        assert_eq!(
            DerivedWriteMode::load(&coordinator.mode),
            DerivedWriteMode::DegradedLoose
        );
        assert!(!deferred::has_pending(root.path()));
        assert_eq!(truth.list_events().unwrap().len(), 2);
        assert_eq!(
            lifecycle.status_read_only().unwrap().availability,
            DerivedAccessAvailability::RebuildRequired
        );
    }

    /// Truth that moves out of band after a receipt was deferred cannot be
    /// settled: the next admission reports the gap and the store requires an
    /// explicit rebuild, as any out-of-band append always did.
    #[test]
    fn an_out_of_band_append_after_a_deferred_receipt_still_requires_rebuild() {
        use crate::session::DerivedWriteAvailabilityV1::Unavailable;
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        let lifecycle = active_product_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let coordinator = DerivedWriteCoordinator::new(lifecycle.clone()).unwrap();
        let held = StoreWriterLock::acquire(root.path()).unwrap();
        let deferred_ack = coordinator
            .record_event_once_acknowledged(&event(0), || truth.record_event_once(&event(0)))
            .unwrap();
        assert_eq!(
            deferred_ack.diagnostics[0].code,
            DEFERRED_RECEIPT_DIAGNOSTIC_CODE
        );
        drop(held);
        truth.record_event_once(&event(7)).unwrap();

        let ack = coordinator
            .record_event_once_acknowledged(&event(1), || truth.record_event_once(&event(1)))
            .unwrap();
        assert_eq!(ack.outcome, EventWriteOutcome::Created);
        assert_eq!(ack.derived.availability, Unavailable);
        assert!(
            ack.diagnostics[0]
                .message
                .contains("deferred derived receipts could not be settled"),
            "{}",
            ack.diagnostics[0].message
        );
        assert!(!deferred::has_pending(root.path()));
        assert_eq!(
            lifecycle.status_read_only().unwrap().availability,
            DerivedAccessAvailability::RebuildRequired
        );
        // A new coordinator over a rebuilt generation is current again.
        drop(coordinator);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        assert_eq!(
            lifecycle.status_read_only().unwrap().availability,
            DerivedAccessAvailability::Current
        );
    }

    #[test]
    fn acknowledged_post_truth_finalization_failure_keeps_success() {
        use crate::session::DerivedWriteAvailabilityV1::Unavailable;
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        active_product_lifecycle(&root)
            .rebuild(|_| LifecycleControl::Continue)
            .unwrap();
        let coordinator = DerivedWriteCoordinator::new(active_product_lifecycle(&root)).unwrap();
        let ack = coordinator
            .record_event_once_acknowledged_with_hook(
                &event(0),
                |point| {
                    if point == AppendCrashPoint::AfterEventPublication {
                        truth.record_event_once(&event(1)).unwrap();
                    }
                },
                || truth.record_event_once(&event(0)),
                catch_up_after_publication,
            )
            .unwrap();
        assert_eq!(ack.outcome, EventWriteOutcome::Created);
        assert_eq!(ack.derived.availability, Unavailable);
        assert!(ack.derived.token.is_none());
        assert_eq!(
            ack.diagnostics[0].code,
            "derived_access_receipt_finalization_failed"
        );
        assert_eq!(truth.list_events().unwrap().len(), 2);
    }

    #[test]
    fn acknowledged_overlapping_calls_keep_their_own_diagnostics() {
        use std::sync::Arc;

        use crate::session::DerivedWriteAvailabilityV1::{CatchingUp, Unavailable};
        let root = TempDir::new().unwrap();
        active_product_lifecycle(&root)
            .rebuild(|_| LifecycleControl::Continue)
            .unwrap();
        let coordinator =
            Arc::new(DerivedWriteCoordinator::new(active_product_lifecycle(&root)).unwrap());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let first_coordinator = coordinator.clone();
        let store_root = root.path().to_path_buf();
        let first = spawn_bounded(move || {
            first_coordinator
                .record_event_once_acknowledged_with_hook(
                    &event(0),
                    |_| {},
                    || EventStore::open(&store_root).record_event_once(&event(0)),
                    |_| {
                        entered_tx.send(()).unwrap();
                        // Stay parked until the test releases it; a failing
                        // test drops the sender, which unparks this call.
                        release_rx.recv().unwrap();
                        Err("first call catch-up failure".into())
                    },
                )
                .unwrap()
        });
        entered_rx
            .recv_timeout(HANG_GUARD)
            .expect("the first call did not enter its catch-up");
        let second_coordinator = Arc::clone(&coordinator);
        let second_root = root.path().to_path_buf();
        let second = spawn_bounded(move || {
            second_coordinator
                .record_event_once_acknowledged(&event(1), || {
                    EventStore::open(&second_root).record_event_once(&event(1))
                })
                .unwrap()
        })
        .wait("the overlapping call waited behind the held catch-up writer lock");
        assert!(
            !first.is_finished(),
            "the overlapping call returned while the first call was still parked in its catch-up"
        );
        release_tx.send(()).unwrap();
        let first = first.wait("the first call did not finish after release");
        assert_eq!(first.derived.availability, CatchingUp);
        assert_eq!(first.derived.token.unwrap().head_sequence, 1);
        assert_eq!(first.diagnostics.len(), 1);
        assert_eq!(
            first.diagnostics[0].code,
            "derived_access_projection_catch_up_deferred"
        );
        assert_eq!(second.derived.availability, Unavailable);
        assert!(second.derived.token.is_none());
        assert_eq!(second.diagnostics.len(), 1);
        assert_eq!(second.diagnostics[0].code, DEFERRED_RECEIPT_DIAGNOSTIC_CODE);
        assert_eq!(coordinator.take_diagnostics().len(), 2);
    }

    #[test]
    fn governed_write_advances_once_and_out_of_band_append_requires_rebuild() {
        let root = TempDir::new().unwrap();
        let store = EventStore::open(root.path());
        store.record_event_once(&event(0)).unwrap();

        let lifecycle = active_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let coordinator =
            DerivedWriteCoordinator::new(active_lifecycle(&root)).expect("current generation");
        let governed = EventStore::open(root.path()).with_coordinator(coordinator);
        let scope = LongitudinalCountingScopeV1::new("d".repeat(64)).unwrap();
        let guard = scope.enter();

        assert_eq!(
            governed.record_event_once(&event(1)).unwrap(),
            EventWriteOutcome::Created
        );
        drop(guard);
        #[cfg(feature = "bench")]
        assert_eq!(
            scope
                .snapshot()
                .derived_access_phases
                .iter()
                .map(|sample| sample.phase)
                .collect::<Vec<_>>(),
            crate::bench_support::derived_access::QualificationDerivedAccessPhaseOperationV1::GovernedWrite
                .expected_phases()
        );
        #[cfg(feature = "bench")]
        assert_eq!(
            scope
                .snapshot()
                .derived_access_phases
                .iter()
                .map(|sample| sample.parent_ordinal)
                .collect::<Vec<_>>(),
            vec![None, Some(0), None, None, Some(3), Some(3), None]
        );
        assert_eq!(
            governed.record_event_once(&event(1)).unwrap(),
            EventWriteOutcome::Existing
        );
        assert_eq!(
            active_lifecycle(&root)
                .open_current()
                .unwrap()
                .unwrap()
                .service()
                .truth_head()
                .unwrap()
                .cursor
                .sequence,
            2
        );

        assert_eq!(
            EventStore::open(root.path())
                .record_event_once(&event(2))
                .unwrap(),
            EventWriteOutcome::Created
        );
        assert!(matches!(
            active_lifecycle(&root).open_current(),
            Err(LifecycleError::RebuildRequired(_))
        ));
    }

    #[test]
    fn product_write_publishes_while_derived_writer_is_busy() {
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        truth.record_event_once(&event(0)).unwrap();
        let lifecycle = active_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let coordinator = DerivedWriteCoordinator::new(lifecycle).unwrap();
        assert!(coordinator.take_diagnostics().is_empty());
        let store_root = root.path().to_path_buf();
        let appended = event(1);
        let idempotency_key = appended.idempotency_key.clone();

        // Keep the contender locked until the product write has responded. The
        // timeout releases it even if a regression starts waiting for this lock.
        let held = StoreWriterLock::acquire(root.path()).unwrap();
        let (result_tx, result_rx) = mpsc::channel();
        let writer = spawn_bounded(move || {
            let store = EventStore::open(&store_root).with_coordinator(coordinator);
            let outcome = store.record_event_once(&appended);
            result_tx
                .send((outcome, store.take_write_diagnostics()))
                .unwrap();
        });
        let result = result_rx.recv_timeout(HANG_GUARD);
        let published_while_busy = truth.event_exists(&idempotency_key).unwrap();
        drop(held);
        writer.wait("the product write did not finish after the writer lock was released");

        let (outcome, diagnostics) =
            result.expect("product truth publication must not require the derived lock");
        assert_eq!(outcome.unwrap(), EventWriteOutcome::Created);
        assert!(published_while_busy);
        assert_eq!(truth.list_events().unwrap().len(), 2);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, DEFERRED_RECEIPT_DIAGNOSTIC_CODE);
        assert!(
            diagnostics[0]
                .message
                .contains("derived-access writer is busy")
        );
    }

    #[test]
    fn qualification_write_waits_for_a_busy_writer_before_publishing_truth() {
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        truth.record_event_once(&event(0)).unwrap();
        let lifecycle = active_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let coordinator = DerivedWriteCoordinator::new_for_qualification(lifecycle.clone())
            .expect("qualification writer admission");
        let appended = event(1);

        let (locked_tx, locked_rx) = mpsc::channel();
        let (observed_tx, observed_rx) = mpsc::channel();
        let store_root = root.path().to_path_buf();
        let idempotency_key = appended.idempotency_key.clone();
        let holder = spawn_bounded(move || {
            let writer_lock = StoreWriterLock::acquire(&store_root).unwrap();
            locked_tx.send(()).unwrap();
            thread::sleep(Duration::from_millis(40));
            observed_tx
                .send(
                    EventStore::open(&store_root)
                        .event_exists(&idempotency_key)
                        .unwrap(),
                )
                .unwrap();
            drop(writer_lock);
        });
        locked_rx
            .recv_timeout(HANG_GUARD)
            .expect("the holder did not take the writer lock");

        // The store is not `Send`, so both qualification writes run on the
        // bounded thread: the first waits for the busy writer, the second
        // replays the same event.
        let writer_root = root.path().to_path_buf();
        let (created, replayed) = spawn_bounded(move || {
            let store = EventStore::open(&writer_root).with_coordinator(coordinator);
            let created = store
                .record_event_once_for_qualification(&appended)
                .map_err(|error| error.to_string());
            let replayed = store
                .record_event_once_for_qualification(&appended)
                .map_err(|error| error.to_string());
            (created, replayed)
        })
        .wait("the qualification write did not finish after the busy writer released its lock");
        assert_eq!(created.unwrap(), EventWriteOutcome::Created);
        assert!(
            !observed_rx
                .recv_timeout(HANG_GUARD)
                .expect("the holder did not report whether truth was published"),
            "qualification must not fall through to loose truth while the derived writer is busy"
        );
        holder.wait("the writer-lock holder did not finish");
        assert_eq!(replayed.unwrap(), EventWriteOutcome::Existing);
        assert_eq!(
            lifecycle.status().unwrap().availability,
            DerivedAccessAvailability::Current
        );
    }

    #[test]
    fn qualification_write_does_not_mask_rebuild_required_before_publication() {
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        truth.record_event_once(&event(0)).unwrap();
        let lifecycle = active_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let coordinator = DerivedWriteCoordinator::new_for_qualification(lifecycle.clone())
            .expect("qualification writer admission");
        let store = EventStore::open(root.path()).with_coordinator(coordinator);
        truth.record_event_once(&event(1)).unwrap();

        let error = store
            .record_event_once_for_qualification(&event(2))
            .unwrap_err();

        assert!(error.to_string().contains("RebuildRequired"));
        assert!(!truth.event_exists(&event(2).idempotency_key).unwrap());
    }

    #[test]
    fn generation_lost_after_admission_degrades_before_truth_publication() {
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        truth.record_event_once(&event(0)).unwrap();
        active_lifecycle(&root)
            .rebuild(|_| LifecycleControl::Continue)
            .unwrap();
        let coordinator =
            DerivedWriteCoordinator::new(active_lifecycle(&root)).expect("current generation");
        active_lifecycle(&root)
            .quarantine_current("forced pre-truth unavailability")
            .unwrap();

        assert_eq!(
            coordinator
                .record_event_once(&event(1), || truth.record_event_once(&event(1)))
                .unwrap(),
            EventWriteOutcome::Created
        );
        assert!(truth.event_exists(&event(1).idempotency_key).unwrap());
        let diagnostics = coordinator.take_diagnostics();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "derived_access_generation_unavailable");
    }

    #[test]
    fn post_truth_derived_failure_returns_created_and_degrades_following_writes() {
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        truth.record_event_once(&event(0)).unwrap();
        let lifecycle = active_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let coordinator =
            DerivedWriteCoordinator::new(active_lifecycle(&root)).expect("current generation");

        let outcome = coordinator
            .record_event_once_with_forced_post_truth_interruption(&event(1), || {
                truth.record_event_once(&event(1))
            })
            .unwrap();

        assert_eq!(outcome, EventWriteOutcome::Created);
        assert!(truth.event_exists(&event(1).idempotency_key).unwrap());
        assert_eq!(
            coordinator.take_diagnostics()[0].code,
            "derived_access_receipt_finalization_failed"
        );
        assert_eq!(
            coordinator
                .record_event_once(&event(2), || truth.record_event_once(&event(2)))
                .unwrap(),
            EventWriteOutcome::Created
        );
    }

    #[test]
    fn out_of_band_create_during_stamp_publication_cannot_be_absorbed() {
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        truth.record_event_once(&event(0)).unwrap();
        let lifecycle = active_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let coordinator =
            DerivedWriteCoordinator::new(active_lifecycle(&root)).expect("current generation");
        let raced = std::cell::Cell::new(false);

        let outcome = coordinator
            .record_event_once_with_hook(
                &event(1),
                |point| {
                    if point == AppendCrashPoint::AfterEventPublication && !raced.replace(true) {
                        assert_eq!(
                            truth.record_event_once(&event(2)).unwrap(),
                            EventWriteOutcome::Created
                        );
                    }
                },
                || truth.record_event_once(&event(1)),
                catch_up_after_publication,
            )
            .unwrap();

        assert_eq!(outcome, EventWriteOutcome::Created);
        assert_ne!(
            active_lifecycle(&root).status().unwrap().availability,
            DerivedAccessAvailability::Current
        );
        assert_eq!(truth.list_events().unwrap().len(), 3);
        assert_eq!(
            coordinator.take_diagnostics()[0].code,
            "derived_access_receipt_finalization_failed"
        );
    }

    #[test]
    fn production_event_publishers_use_the_resolved_event_store_factory() {
        const WRITERS: &[(&str, &str)] = &[
            ("capture", include_str!("../workflow/capture.rs")),
            ("ingest", include_str!("../workflow/ingest.rs")),
            (
                "observation",
                include_str!("../workflow/observation/add.rs"),
            ),
            ("assessment", include_str!("../workflow/assessment/add.rs")),
            ("validation", include_str!("../workflow/validation/add.rs")),
            (
                "input request open",
                include_str!("../workflow/input_request/open.rs"),
            ),
            (
                "input request respond",
                include_str!("../workflow/input_request/respond.rs"),
            ),
            (
                "association",
                include_str!("../workflow/association/mod.rs"),
            ),
            ("change", include_str!("../workflow/change.rs")),
            ("fact port", include_str!("../workflow/fact_port.rs")),
            ("landing", include_str!("../workflow/landing.rs")),
            (
                "artifact removal",
                include_str!("../workflow/artifact_removal/mod.rs"),
            ),
            (
                "event signature",
                include_str!("../workflow/event_signature/mod.rs"),
            ),
        ];
        for (name, source) in WRITERS {
            assert!(
                source.contains("write_store.event_store()?"),
                "{name} bypasses the resolved event-store factory"
            );
            assert!(
                !source.contains("EventStore::from_backend(write_store.backend())"),
                "{name} still constructs a backend-only product writer"
            );
        }

        let bundle = include_str!("../store/bundle.rs");
        let migration = include_str!("../workflow/store_migrate_common_dir.rs");
        let link = include_str!("../workflow/store_link.rs");
        assert!(bundle.contains("import_store_bundle_into_with_verification"));
        assert!(migration.contains("event_store_for_explicit_target"));
        assert!(link.contains("event_store_for_explicit_target"));
    }

    #[test]
    fn bounded_admission_and_append_do_not_walk_event_directory_entries() {
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        for index in 0..3 {
            truth.record_event_once(&event(index)).unwrap();
        }
        let lifecycle = active_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let admission = counting_scope('a');
        let coordinator = {
            let _guard = admission.enter();
            DerivedWriteCoordinator::new(active_lifecycle(&root)).unwrap()
        };
        assert_eq!(admission.snapshot().counters.directory_entries_walked, 0);

        let append = counting_scope('b');
        {
            let _guard = append.enter();
            coordinator
                .record_event_once(&event(3), || truth.record_event_once(&event(3)))
                .unwrap();
        }
        assert_eq!(append.snapshot().counters.directory_entries_walked, 0);
    }

    #[test]
    fn rebuilt_change_generation_seeds_only_bodyless_authority_record_identities() {
        let (root, _backend, lifecycle) = ready_change_lifecycle();
        let connection = current_projection_connection(&lifecycle);
        let columns = connection
            .prepare("PRAGMA table_info(authority_record_identity)")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, String>(2)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();

        assert_eq!(
            columns,
            vec![
                ("key_digest".to_owned(), "BLOB".to_owned()),
                ("record_hash".to_owned(), "BLOB".to_owned()),
                ("event_payload_hash".to_owned(), "BLOB".to_owned()),
            ],
            "the published generation must persist the normalized bodyless authority identity set"
        );

        let (record_count, event_count, malformed_digest_count): (i64, i64, i64) = connection
            .query_row(
                "SELECT COUNT(*),
                        SUM(CASE WHEN event_payload_hash IS NOT NULL THEN 1 ELSE 0 END),
                        SUM(CASE
                                WHEN length(key_digest) != 32
                                  OR length(record_hash) != 32
                                  OR (event_payload_hash IS NOT NULL
                                      AND length(event_payload_hash) != 32)
                                THEN 1 ELSE 0
                            END)
                 FROM authority_record_identity",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let strict = inspect_journal_records(
            StoreBackend::Local(root.path().to_path_buf())
                .journal()
                .as_ref(),
        )
        .unwrap();
        assert_eq!(
            u64::try_from(record_count).unwrap(),
            strict.cursor.journal_record_count
        );
        assert_eq!(
            u64::try_from(event_count).unwrap(),
            strict.cursor.event_count
        );
        assert_eq!(malformed_digest_count, 0);
    }

    #[test]
    fn governed_change_prefixes_reproduce_the_exact_frozen_authority_cursor() {
        let (_root, backend, lifecycle) = ready_change_lifecycle();
        assert_bodyless_authority_matches_strict(&backend, &lifecycle);

        let coordinator = DerivedWriteCoordinator::new(lifecycle.clone()).unwrap();
        let governed = EventStore::from_backend(&backend).with_coordinator(coordinator);
        for index in 40..43 {
            assert_eq!(
                governed.record_event_once(&event(index)).unwrap(),
                EventWriteOutcome::Created
            );
            assert_bodyless_authority_matches_strict(&backend, &lifecycle);
        }
    }

    #[test]
    fn governed_change_catch_up_counts_bodyless_authority_maintenance_separately() {
        let (_root, backend, lifecycle) = ready_change_lifecycle();
        let coordinator = DerivedWriteCoordinator::new(lifecycle.clone()).unwrap();
        let governed = EventStore::from_backend(&backend).with_coordinator(coordinator);
        let scope = counting_scope('c');
        {
            let _guard = scope.enter();
            assert_eq!(
                governed.record_event_once(&event(49)).unwrap(),
                EventWriteOutcome::Created
            );
        }

        let snapshot = scope.snapshot();
        let phase = snapshot
            .derived_access_phases
            .iter()
            .find(|sample| {
                sample.phase
                    == LongitudinalDerivedAccessPhaseV1::GovernedWriteAuthorityCursorMaintenance
            })
            .expect("Change catch-up records authority cursor maintenance");
        let parent = snapshot
            .derived_access_phases
            .iter()
            .find(|sample| Some(sample.ordinal) == phase.parent_ordinal)
            .expect("authority maintenance retains its catch-up parent");

        assert_eq!(
            phase.ownership,
            LongitudinalDerivedAccessPhaseOwnershipV1::DerivedAccess
        );
        assert_eq!(
            parent.phase,
            LongitudinalDerivedAccessPhaseV1::GovernedWriteCatchUp
        );
        assert_eq!(
            phase.counters.authority_identity_rows_scanned,
            authority_identity_count(&lifecycle)
        );
        assert_eq!(phase.counters.directory_entries_walked, 0);
        assert_eq!(phase.counters.carrier_opens, 0);
        assert_eq!(phase.counters.carrier_bytes_read, 0);
        assert_eq!(phase.counters.event_decodes, 0);
        assert_eq!(phase.counters.event_validations, 0);
        assert_eq!(phase.counters.event_folds, 0);
    }

    #[test]
    fn current_change_read_does_not_run_authority_cursor_maintenance() {
        let (root, backend, lifecycle) = ready_change_lifecycle();
        let access = DerivedHistoryAccess::from_mode(DerivedHistoryMode::Active {
            lifecycle,
            current: Mutex::new(None),
            store_identity: opaque_path_identity("store", root.path()).unwrap(),
            backend,
        });
        let scope = counting_scope('e');
        {
            let _guard = scope.enter();
            assert!(matches!(access.current().unwrap(), CurrentRead::Ready(_)));
        }

        let snapshot = scope.snapshot();
        assert_eq!(snapshot.counters.authority_identity_rows_scanned, 0);
        assert_eq!(snapshot.counters.directory_entries_walked, 0);
        assert_eq!(snapshot.counters.event_decodes, 0);
        assert_eq!(snapshot.counters.event_validations, 0);
        assert!(snapshot.derived_access_phases.iter().all(|sample| {
            sample.phase
                != LongitudinalDerivedAccessPhaseV1::GovernedWriteAuthorityCursorMaintenance
        }));
    }

    #[test]
    fn governed_change_catch_up_atomically_advances_the_live_checkpoint() {
        let (_root, backend, lifecycle) = ready_change_lifecycle();
        let before = read_live_checkpoint(&lifecycle);
        let before_hash = before.checkpoint_sha256.clone();
        let before_anchor = before.reader_receipt_sha256.clone();

        let coordinator = DerivedWriteCoordinator::new(lifecycle.clone()).unwrap();
        let governed = EventStore::from_backend(&backend).with_coordinator(coordinator);
        assert_eq!(
            governed.record_event_once(&event(50)).unwrap(),
            EventWriteOutcome::Created
        );

        let after = read_live_checkpoint(&lifecycle);
        assert_eq!(after.reader_receipt_sha256, before_anchor);
        assert_ne!(after.checkpoint_sha256, before_hash);
        assert_eq!(
            after.checkpoint_sha256,
            reader_projection_checkpoint_sha256_v1(&after).unwrap()
        );
        assert_eq!(
            after.truth_cursor.sequence,
            before.truth_cursor.sequence + 1
        );
        assert_eq!(
            after.authority_cursor.event_count,
            after.truth_cursor.sequence
        );
        assert_eq!(after.locator_checkpoint.applied_cursor, after.truth_cursor);
        assert_eq!(after.locator_checkpoint.observed_cursor, after.truth_cursor);
        assert_eq!(after.semantic_checkpoint.applied_cursor, after.truth_cursor);
        assert_eq!(after.product_checkpoint.applied_cursor, after.truth_cursor);
        assert_eq!(
            after.authority_cursor,
            inspect_journal_records(backend.journal().as_ref())
                .unwrap()
                .cursor
        );
    }

    #[test]
    fn interrupted_change_catch_up_rolls_back_identity_and_checkpoint_then_resumes() {
        let (root, backend, lifecycle) = ready_change_lifecycle();
        let before_cursor = current_cursor(&lifecycle);
        let before_checkpoint = read_live_checkpoint_bytes(&lifecycle);
        let before_identity_count = authority_identity_count(&lifecycle);
        let truth = EventStore::from_backend(&backend);
        let interrupted_event = event(51);
        let coordinator = DerivedWriteCoordinator::new(lifecycle.clone()).unwrap();

        let ack = coordinator
            .record_event_once_acknowledged_with_hook(
                &interrupted_event,
                |_| {},
                || truth.record_event_once(&interrupted_event),
                |_| Err("forced catch-up deferral before semantic application".to_owned()),
            )
            .unwrap();
        assert_eq!(ack.outcome, EventWriteOutcome::Created);
        assert_eq!(
            ack.derived.availability,
            crate::session::DerivedWriteAvailabilityV1::CatchingUp
        );
        let token = ack.derived.token.unwrap();
        assert_eq!(token.epoch, before_cursor.epoch);
        assert_eq!(token.head_sequence, before_cursor.sequence + 1);
        assert_eq!(
            lifecycle.status().unwrap().availability,
            DerivedAccessAvailability::CatchingUp
        );

        assert!(
            lifecycle
                .maintain_current_generation_with_interruption(512)
                .is_err()
        );
        assert_eq!(read_live_checkpoint_bytes(&lifecycle), before_checkpoint);
        assert_eq!(authority_identity_count(&lifecycle), before_identity_count);

        drop(coordinator);
        let lifecycle = active_product_lifecycle(&root);
        assert!(lifecycle.maintain_current_generation().unwrap());
        let recovered = lifecycle
            .open_current()
            .unwrap()
            .unwrap()
            .service()
            .locator_checkpoint()
            .unwrap();
        let checkpoint = read_live_checkpoint(&lifecycle);
        assert_eq!(checkpoint.truth_cursor, recovered);
        assert_eq!(checkpoint.truth_cursor.sequence, token.head_sequence);
        assert_eq!(
            truth
                .read_stored_event(&interrupted_event.idempotency_key)
                .unwrap(),
            interrupted_event
        );
        assert_eq!(
            authority_identity_count(&lifecycle),
            before_identity_count + 1
        );
        assert_eq!(
            checkpoint.authority_cursor,
            inspect_journal_records(backend.journal().as_ref())
                .unwrap()
                .cursor
        );
        assert_eq!(
            lifecycle.status().unwrap().availability,
            DerivedAccessAvailability::Current
        );
    }

    #[test]
    fn cold_reader_defers_interrupted_catch_up_to_the_shared_maintenance_worker() {
        let (root, backend, lifecycle) = ready_change_lifecycle();
        let generation_id = lifecycle
            .published_generation_id()
            .unwrap()
            .expect("ready fixture has a current generation");
        let truth = EventStore::from_backend(&backend);
        let interrupted_event = event(52);
        let coordinator = DerivedWriteCoordinator::new(lifecycle.clone()).unwrap();
        assert_eq!(
            coordinator
                .record_event_once_with_hook(
                    &interrupted_event,
                    |_| {},
                    || truth.record_event_once(&interrupted_event),
                    |_| Err("forced catch-up deferral before reader recovery".to_owned()),
                )
                .unwrap(),
            EventWriteOutcome::Created
        );

        let access = DerivedHistoryAccess::from_mode(DerivedHistoryMode::Active {
            lifecycle: lifecycle.clone(),
            current: Mutex::new(None),
            store_identity: opaque_path_identity("store", root.path()).unwrap(),
            backend,
        });
        assert!(matches!(
            access.current().unwrap(),
            CurrentRead::Unavailable(DerivedHistoryStatus {
                availability: DerivedHistoryAvailability::CatchingUp,
                ..
            })
        ));

        let deadline = std::time::Instant::now() + HANG_GUARD;
        loop {
            let status = lifecycle.status().unwrap();
            if status.availability == DerivedAccessAvailability::Current {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "maintenance worker did not resume the interrupted projection: {status:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(matches!(access.current().unwrap(), CurrentRead::Ready(_)));
        assert_eq!(
            lifecycle.published_generation_id().unwrap().as_deref(),
            Some(generation_id.as_str()),
            "catch-up must preserve the current generation"
        );
    }

    #[test]
    fn explicit_active_target_factory_uses_the_product_store_identity() {
        let root = TempDir::new().unwrap();
        let identity = opaque_path_identity("store", root.path()).unwrap();
        let lifecycle = DerivedAccessLifecycle::new(
            DerivedAccessProfile::SqliteWalBodylessV1,
            root.path(),
            identity,
        )
        .unwrap();
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();

        let store =
            event_store_for_explicit_target(root.path(), DerivedAccessProfile::SqliteWalBodylessV1)
                .unwrap();
        assert_eq!(
            store.record_event_once(&event(0)).unwrap(),
            EventWriteOutcome::Created
        );
    }

    #[test]
    fn off_factory_is_sidecar_free_and_active_reopen_detects_the_off_write() {
        let root = TempDir::new().unwrap();
        let identity = opaque_path_identity("store", root.path()).unwrap();
        DerivedAccessLifecycle::new(
            DerivedAccessProfile::SqliteWalBodylessV1,
            root.path(),
            identity,
        )
        .unwrap()
        .rebuild(|_| LifecycleControl::Continue)
        .unwrap();
        let active =
            event_store_for_explicit_target(root.path(), DerivedAccessProfile::SqliteWalBodylessV1)
                .unwrap();
        active.record_event_once(&event(0)).unwrap();

        let off = event_store_for_explicit_target(root.path(), DerivedAccessProfile::Off).unwrap();
        assert_eq!(
            off.record_event_once(&event(1)).unwrap(),
            EventWriteOutcome::Created
        );
        let reopened =
            event_store_for_explicit_target(root.path(), DerivedAccessProfile::SqliteWalBodylessV1)
                .expect("stale disposable state degrades instead of blocking truth");
        assert_eq!(
            reopened.record_event_once(&event(2)).unwrap(),
            EventWriteOutcome::Created
        );
        assert_eq!(
            reopened.take_write_diagnostics()[0].code,
            "derived_access_generation_unavailable"
        );
        assert_eq!(
            EventStore::open(root.path()).list_events().unwrap().len(),
            3
        );
    }

    #[test]
    fn governed_duplicate_preserves_divergent_signature_semantics_without_advancing() {
        let root = TempDir::new().unwrap();
        active_product_lifecycle(&root)
            .rebuild(|_| LifecycleControl::Continue)
            .unwrap();
        let store =
            event_store_for_explicit_target(root.path(), DerivedAccessProfile::SqliteWalBodylessV1)
                .unwrap();
        assert_eq!(
            store.record_event_once(&signed_event(0, 'A')).unwrap(),
            EventWriteOutcome::Created
        );
        assert_eq!(
            store.record_event_once(&signed_event(0, 'B')).unwrap(),
            EventWriteOutcome::ExistingDivergentSignature
        );
        assert_eq!(
            active_product_lifecycle(&root)
                .open_current()
                .unwrap()
                .unwrap()
                .service()
                .truth_head()
                .unwrap()
                .cursor
                .sequence,
            1
        );
    }

    #[test]
    fn bundle_batch_uses_the_same_governed_writer() {
        let source = TempDir::new().unwrap();
        let source_store = EventStore::open(source.path());
        for index in 0..3 {
            source_store.record_event_once(&event(index)).unwrap();
        }
        let target = TempDir::new().unwrap();
        active_product_lifecycle(&target)
            .rebuild(|_| LifecycleControl::Continue)
            .unwrap();
        let target_store = event_store_for_explicit_target(
            target.path(),
            DerivedAccessProfile::SqliteWalBodylessV1,
        )
        .unwrap();

        let result = import_store_bundle_into_with_verification(
            source.path(),
            target.path(),
            &target_store,
            EventVerificationPolicy::advisory(),
            TrustSet::default(),
        )
        .unwrap();

        assert_eq!(result.events_created, 3);
        assert_eq!(
            active_product_lifecycle(&target)
                .open_current()
                .unwrap()
                .unwrap()
                .service()
                .truth_head()
                .unwrap()
                .cursor
                .sequence,
            3
        );
    }

    #[test]
    fn duplicate_after_head_crash_recovers_and_catches_projections_up() {
        let root = TempDir::new().unwrap();
        let lifecycle = active_product_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        let publication = lifecycle.paths().current_publication().unwrap().unwrap();
        let generation = lifecycle.paths().generation(&publication.generation_id);
        let identity = opaque_path_identity("store", root.path()).unwrap();
        let ledger = SqliteCursorLedger::open_immutable_at(
            root.path(),
            &generation,
            CursorLedgerIdentity::new(identity),
        )
        .unwrap();
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ledger
                .append_event_with_hook(&event(0), "crash:after-head", |point| {
                    if point == AppendCrashPoint::AfterHeadBeforeIntentRetirement {
                        panic!("forced crash after head");
                    }
                })
                .unwrap();
        }));
        assert!(interrupted.is_err());

        let store =
            event_store_for_explicit_target(root.path(), DerivedAccessProfile::SqliteWalBodylessV1)
                .unwrap();
        assert_eq!(
            store.record_event_once(&event(0)).unwrap(),
            EventWriteOutcome::Existing
        );
        assert_eq!(
            active_product_lifecycle(&root)
                .status()
                .unwrap()
                .availability,
            DerivedAccessAvailability::Current
        );
    }

    #[test]
    fn catch_up_failure_remains_retryable_without_quarantining_the_generation() {
        let root = TempDir::new().unwrap();
        let truth = EventStore::open(root.path());
        active_product_lifecycle(&root)
            .rebuild(|_| LifecycleControl::Continue)
            .unwrap();
        let coordinator = DerivedWriteCoordinator::new(active_product_lifecycle(&root))
            .expect("current generation");

        assert_eq!(
            coordinator
                .record_event_once_with_hook(
                    &event(0),
                    |_| {},
                    || truth.record_event_once(&event(0)),
                    |_| Err("forced projection catch-up failure".to_owned()),
                )
                .unwrap(),
            EventWriteOutcome::Created
        );
        assert_eq!(
            coordinator.take_diagnostics()[0].code,
            "derived_access_projection_catch_up_deferred"
        );
        assert_eq!(
            active_product_lifecycle(&root)
                .status()
                .unwrap()
                .availability,
            DerivedAccessAvailability::CatchingUp
        );

        assert_eq!(
            coordinator
                .record_event_once(&event(1), || truth.record_event_once(&event(1)))
                .unwrap(),
            EventWriteOutcome::Created
        );
        assert_eq!(
            active_product_lifecycle(&root)
                .status()
                .unwrap()
                .availability,
            DerivedAccessAvailability::Current
        );
    }

    #[test]
    fn concurrent_product_writers_preserve_authoritative_events() {
        let root = TempDir::new().unwrap();
        let identity = opaque_path_identity("store", root.path()).unwrap();
        DerivedAccessLifecycle::new(
            DerivedAccessProfile::SqliteWalBodylessV1,
            root.path(),
            identity,
        )
        .unwrap()
        .rebuild(|_| LifecycleControl::Continue)
        .unwrap();

        let mut first = product_writer_child(root.path(), 0);
        let mut second = product_writer_child(root.path(), 1);
        assert!(first.wait().unwrap().success());
        assert!(second.wait().unwrap().success());
        assert_eq!(
            EventStore::open(root.path()).list_events().unwrap().len(),
            2
        );
        assert_eq!(
            event_store_for_explicit_target(
                root.path(),
                DerivedAccessProfile::SqliteWalBodylessV1,
            )
            .unwrap()
            .record_event_once(&event(1))
            .unwrap(),
            EventWriteOutcome::Existing
        );
    }

    #[test]
    #[ignore = "spawned by concurrent_product_writers_preserve_authoritative_events"]
    fn product_writer_child_entrypoint() {
        let root =
            std::path::PathBuf::from(std::env::var_os("POINTBREAK_TEST_WRITER_ROOT").unwrap());
        let index = std::env::var("POINTBREAK_TEST_WRITER_INDEX")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let store =
            event_store_for_explicit_target(&root, DerivedAccessProfile::SqliteWalBodylessV1)
                .unwrap();
        assert_eq!(
            store.record_event_once(&event(index)).unwrap(),
            EventWriteOutcome::Created
        );
    }

    fn product_writer_child(root: &std::path::Path, index: usize) -> std::process::Child {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "session::derived_access::writer::tests::product_writer_child_entrypoint",
                "--nocapture",
            ])
            .env("POINTBREAK_TEST_WRITER_ROOT", root)
            .env("POINTBREAK_TEST_WRITER_INDEX", index.to_string())
            .spawn()
            .unwrap()
    }

    fn counting_scope(discriminator: char) -> LongitudinalCountingScopeV1 {
        LongitudinalCountingScopeV1::new(discriminator.to_string().repeat(64)).unwrap()
    }

    fn active_lifecycle(root: &TempDir) -> DerivedAccessLifecycle {
        DerivedAccessLifecycle::new(
            DerivedAccessProfile::SqliteWalBodylessV1,
            root.path(),
            "store:test",
        )
        .unwrap()
    }

    fn active_product_lifecycle(root: &TempDir) -> DerivedAccessLifecycle {
        DerivedAccessLifecycle::new(
            DerivedAccessProfile::SqliteWalBodylessV1,
            root.path(),
            opaque_path_identity("store", root.path()).unwrap(),
        )
        .unwrap()
    }

    fn ready_change_lifecycle() -> (TempDir, StoreBackend, DerivedAccessLifecycle) {
        let root = TempDir::new().unwrap();
        let backend = StoreBackend::Local(root.path().to_path_buf());
        write_capability_fixture_for_test(backend.journal().as_ref(), CapabilityFixtureState::L2)
            .unwrap();
        let lifecycle = active_product_lifecycle(&root);
        lifecycle.rebuild(|_| LifecycleControl::Continue).unwrap();
        (root, backend, lifecycle)
    }

    fn current_projection_connection(lifecycle: &DerivedAccessLifecycle) -> Connection {
        let publication = lifecycle.paths().current_publication().unwrap().unwrap();
        let database = lifecycle
            .paths()
            .generation(&publication.generation_id)
            .join("cursor.sqlite3");
        Connection::open_with_flags(
            database,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap()
    }

    fn authority_identity_count(lifecycle: &DerivedAccessLifecycle) -> u64 {
        let count = current_projection_connection(lifecycle)
            .query_row(
                "SELECT COUNT(*) FROM authority_record_identity",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        u64::try_from(count).unwrap()
    }

    fn read_live_checkpoint_bytes(lifecycle: &DerivedAccessLifecycle) -> Vec<u8> {
        current_projection_connection(lifecycle)
            .query_row(
                "SELECT checkpoint_json
                 FROM reader_projection_checkpoint
                 WHERE singleton = 1",
                [],
                |row| row.get::<_, String>(0).map(String::into_bytes),
            )
            .unwrap()
    }

    fn read_live_checkpoint(lifecycle: &DerivedAccessLifecycle) -> ReaderProjectionCheckpointV1 {
        serde_json::from_slice(&read_live_checkpoint_bytes(lifecycle)).unwrap()
    }

    fn assert_bodyless_authority_matches_strict(
        backend: &StoreBackend,
        lifecycle: &DerivedAccessLifecycle,
    ) {
        let strict = inspect_journal_records(backend.journal().as_ref()).unwrap();
        let derived = bodyless_authority_cursor(
            &current_projection_connection(lifecycle),
            strict.cursor.capability_set_hash.clone(),
        );
        assert_eq!(derived, strict.cursor);
    }

    fn bodyless_authority_cursor(
        connection: &Connection,
        capability_set_hash: String,
    ) -> AuthorityCursorV2 {
        let mut statement = connection
            .prepare(
                "SELECT lower(hex(key_digest)),
                        lower(hex(record_hash)),
                        CASE WHEN event_payload_hash IS NULL THEN NULL
                             ELSE lower(hex(event_payload_hash)) END
                 FROM authority_record_identity
                 ORDER BY key_digest, event_payload_hash",
            )
            .unwrap();
        let identities = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let records = identities
            .iter()
            .map(|(key_digest, record_hash, _)| {
                serde_json::json!({
                    "keyDigest": key_digest,
                    "recordHash": format!("sha256:{record_hash}"),
                })
            })
            .collect::<Vec<_>>();
        let events = identities
            .iter()
            .filter_map(|(key_digest, _, payload_hash)| {
                payload_hash.as_ref().map(|payload_hash| {
                    serde_json::json!({
                        "eventId": format!("evt:sha256:{key_digest}"),
                        "payloadHash": format!("sha256:{payload_hash}"),
                    })
                })
            })
            .collect::<Vec<_>>();
        AuthorityCursorV2 {
            schema: AUTHORITY_CURSOR_SCHEMA_V2.to_owned(),
            journal_record_count: identities.len() as u64,
            event_count: events.len() as u64,
            journal_record_set_hash: sha256_json_prefixed(&serde_json::json!({
                "schema": "pointbreak.journal-record-set.v1",
                "records": records,
            }))
            .unwrap(),
            event_set_hash: sha256_json_prefixed(&serde_json::json!({
                "schema": "shore.event-set.v1",
                "events": events,
            }))
            .unwrap(),
            capability_set_hash,
        }
    }

    fn event(index: usize) -> ShoreEvent {
        let journal_id = JournalId::new(format!("journal:governed:{index}"));
        ShoreEvent::new(
            EventType::ReviewInitialized,
            ReviewInitializedPayload::idempotency_key(&journal_id),
            EventTarget::for_journal(journal_id),
            Writer::shore_local("test"),
            ReviewInitializedPayload {},
            format!("2026-07-29T00:00:{index:02}Z"),
        )
        .unwrap()
    }

    fn signed_event(index: usize, signature_byte: char) -> ShoreEvent {
        let mut event = event(index);
        event.signer = Some(
            SignerId::parse("did:key:z6MkehRgf7yJbgaGfYsdoAsKdBPE3dj2CYhowQdcjqSJgvVd").unwrap(),
        );
        event.signature =
            Some(EventSignature::new_ed25519_v1(signature_byte.to_string().repeat(86)).unwrap());
        event
    }
}
