//! The single admitted repository consumer. Public/shared-host routing stays closed.
use std::cell::RefCell;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::ledger::c4;
use super::{enrollment, native, owner};
use crate::canonical_hash::{sha256_bytes_hex, sha256_json_hex};
use crate::crypto::EventSigner;
use crate::error::{Result, ShoreError};
use crate::paths::CommonDirPaths;
use crate::session::derived_access::product_contract::DerivedAccessProfile;
use crate::session::event::{ShoreEvent, Writer};
use crate::session::store::authority_lock::{
    PhysicalFileIdentity, StoreAuthorityLock, file_identity, open_identity_path,
};
use crate::session::store::family_topology::CloneBindingGuard;
use crate::session::store::resolution::resolve_owned_change_store;
use crate::session::{DerivedWriteAcknowledgementV1, EventWriteOutcome};

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::session) struct ConsumerAcknowledgement {
    authority_outcome: EventWriteOutcome,
    append_settlement: AppendSettlement,
    pub(in crate::session) derived: DerivedWriteAcknowledgementV1,
    attempt_id: String,
    head: Option<u64>,
    detail: Option<String>,
}
impl ConsumerAcknowledgement {
    pub(in crate::session) fn new(
        profile: DerivedAccessProfile,
        authority_outcome: EventWriteOutcome,
        finalized: bool,
        attempt_id: String,
        head: Option<u64>,
        detail: Option<String>,
    ) -> Self {
        Self {
            authority_outcome,
            append_settlement: if finalized {
                AppendSettlement::Confirmed
            } else {
                AppendSettlement::Unsettled
            },
            derived: if !finalized {
                DerivedWriteAcknowledgementV1::unavailable()
            } else if profile == DerivedAccessProfile::Off {
                DerivedWriteAcknowledgementV1::off()
            } else {
                DerivedWriteAcknowledgementV1::not_observed()
            },
            attempt_id,
            head: if finalized { head } else { None },
            detail,
        }
    }
}
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum AppendSettlement {
    Confirmed,
    Unsettled,
}

struct CommandState {
    request: String,
    enroll_empty: bool,
    used: bool,
    cut: Option<&'static str>,
    binding: Option<(Rc<CloneBindingGuard>, PathBuf, PathBuf)>,
    diagnostic: Option<String>,
    step_events: bool,
    prepared: Option<Rc<PreparedOperation>>,
    progress: InvocationProgress,
}
thread_local! {
    static COMMAND: RefCell<Option<CommandState>> = const { RefCell::new(None) };
}

/// A non-Send, whole-command owner; only main's private Change branch creates it.
#[doc(hidden)]
pub struct OwnedChangeCommand {
    _permit: owner::OwnedProcessPermit,
}
impl OwnedChangeCommand {
    #[doc(hidden)]
    pub fn cut_after_next_intent(&self) {
        COMMAND.with(|slot| {
            slot.borrow_mut()
                .as_mut()
                .expect("owned change command")
                .cut = Some("after-new-intent")
        });
    }
}
impl Drop for OwnedChangeCommand {
    fn drop(&mut self) {
        COMMAND.with(|slot| *slot.borrow_mut() = None);
    }
}

/// Select one private repository mutation before parsing, tracing or workers.
///
/// # Safety
/// The caller owns the entire disposable process and must run only the audited
/// Change create/capture or observation add handler while this value lives. No embedding host,
/// sibling operation or background worker may need continued execution. The
/// terminal callback must exit immediately without unwinding. Arguments or
/// environment alone never grant this authority.
#[doc(hidden)]
pub unsafe fn enter_owned_change_command(
    request: String,
    enroll_empty: bool,
    cut_after_presence: bool,
    step_events: bool,
    terminate: fn(owner::OwnedProcessFailure) -> !,
) -> Result<OwnedChangeCommand> {
    #[cfg(windows)]
    if step_events {
        return Err(refuse(
            "interactive event stepping is unavailable on Windows",
        ));
    }
    enrollment::validate_request(&request, true, "review_change_revision_progress_v1")?;
    // SAFETY: inherited from the audited main branch's whole-process contract.
    let permit = unsafe { owner::OwnedProcessPermit::enter(terminate) }?;
    COMMAND.with(|slot| {
        *slot.borrow_mut() = Some(CommandState {
            request,
            enroll_empty,
            used: false,
            cut: cut_after_presence.then_some("after-presence-owner-finish"),
            binding: None,
            diagnostic: None,
            step_events,
            prepared: None,
            progress: InvocationProgress::default(),
        });
    });
    Ok(OwnedChangeCommand { _permit: permit })
}

pub(in crate::session) fn selected() -> bool {
    COMMAND.with(|slot| slot.borrow().is_some())
}

#[doc(hidden)]
pub fn take_owned_change_diagnostic() -> Option<String> {
    COMMAND.with(|slot| {
        slot.borrow_mut()
            .as_mut()
            .and_then(|state| state.diagnostic.take())
    })
}

/// Runs at the EventStore publication boundary, after C4's durable intent.
/// Raw-root foundation controls have no command state and retain their contract.
pub(in crate::session) fn validate_publication(root: &Path) -> Result<()> {
    COMMAND.with(|slot| {
        let state = slot.borrow();
        let Some(state) = state.as_ref() else {
            return Ok(());
        };
        let (clone, common, expected) = state
            .binding
            .as_ref()
            .ok_or_else(|| refuse("missing clone binding"))?;
        if expected != root {
            return Err(refuse("publication root changed"));
        }
        clone.validate(common)
    })
}
fn refuse(message: &str) -> ShoreError {
    ShoreError::Message(format!("owned_process_required; {message}"))
}

// A lexical slot owner clears the extra Rc on every exit. Consumer's local
// clone remains alive until all authority/root handles have subsequently dropped.
struct BindingScope;
impl BindingScope {
    fn install(clone: Rc<CloneBindingGuard>, common: &Path, root: &Path) -> Result<Self> {
        COMMAND.with(|slot| {
            let mut state = slot.borrow_mut();
            let state = state.as_mut().ok_or_else(|| refuse("command ended"))?;
            if state.binding.is_some() {
                return Err(refuse("overlapping event admission"));
            }
            state.binding = Some((clone, common.to_path_buf(), root.to_path_buf()));
            Ok(Self)
        })
    }
}
impl Drop for BindingScope {
    fn drop(&mut self) {
        COMMAND.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.binding = None;
            }
        });
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::session) struct CaptureAnchor {
    pub epoch: String,
    pub head: u64,
    pub prefix: String,
}

#[cfg(any(target_os = "macos", windows))]
pub(in crate::session) fn observation_operation_id(event_key: &str) -> String {
    format!(
        "observation-operation:{}",
        sha256_bytes_hex(event_key.as_bytes())
    )
}

/// Read before opening any mutation/clone guard. Returned values contain no
/// native owner; the new authority admission must validate the detached anchor.
#[cfg(any(target_os = "macos", windows))]
pub(in crate::session) fn capture_anchor(
    repo: &Path,
    actor: &str,
    cursor: &str,
) -> Result<CaptureAnchor> {
    with_cursor_admission(repo, actor, cursor, |_, anchor| Ok(anchor))
}

#[cfg(any(target_os = "macos", windows))]
pub(in crate::session) fn with_cursor_admission<T>(
    repo: &Path,
    actor: &str,
    cursor: &str,
    selected: impl FnOnce(&super::ReadContext, CaptureAnchor) -> Result<T>,
) -> Result<T> {
    let decoded = crate::session::ReviewCursorV1::decode_token(cursor)?;
    let request = COMMAND
        .with(|slot| slot.borrow().as_ref().map(|s| s.request.clone()))
        .ok_or_else(|| refuse("missing command"))?;
    owner::with_change_data_phase(|| {
        let _work = super::enter_data_work(
            super::AuditLimits::default(),
            std::sync::Arc::new(AtomicBool::new(false)),
        )?;
        let context = super::ReadContext::begin(repo, &request, actor)?;
        let (_, anchor) = super::data::current_cursor(
            &context,
            &decoded.change_id,
            Some(&decoded.revision.revision_id),
            Some(cursor),
        )?;
        selected(&context, anchor)
    })
}

pub(in crate::session) struct Consumer {
    _binding: BindingScope,
    #[cfg(windows)]
    prepared_directories: Vec<File>,
    #[cfg(windows)]
    _pinned_store: File,
    authority: StoreAuthorityLock,
    named_authority: File,
    root: native::NativeRootHandle,
    repository: native::NativeRootHandle,
    clone: Rc<CloneBindingGuard>,
    common: PathBuf,
    canonical: PathBuf,
    request: String,
    actor: String,
    profile: DerivedAccessProfile,
}
impl Consumer {
    pub(in crate::session) fn begin(
        repo: &Path,
        signer: &(dyn EventSigner + Send + Sync),
        writer: Writer,
    ) -> Result<Self> {
        owner::require_quiescent()?;
        let (request, enroll_empty) = COMMAND.with(|slot| {
            let mut state = slot.borrow_mut();
            let state = state
                .as_mut()
                .ok_or_else(|| refuse("private command owner missing"))?;
            if state.used {
                return Err(refuse("one Change operation per process"));
            }
            state.used = true;
            Ok((state.request.clone(), state.enroll_empty))
        })?;
        let consumer = Self::open(
            repo,
            &request,
            writer.actor_id.as_str(),
            enroll_empty,
            &AtomicBool::new(false),
        )?;
        let has_selector =
            match fs::symlink_metadata(consumer.canonical.join("append-progress/active.json")) {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(ShoreError::Message(error.to_string())),
            };
        if enroll_empty && !has_selector {
            // One uninterrupted E0–E6 admission; never repeated between events.
            enrollment::enroll(
                &consumer.root,
                &consumer.authority,
                &request,
                true,
                "review_change_revision_progress_v1",
                signer,
                writer,
                &crate::session::current_timestamp(),
            )?;
        } else {
            c4::admit(
                &consumer.root,
                &consumer.authority,
                &request,
                &consumer.actor,
            )?;
        }
        consumer.validate()?;
        Ok(consumer)
    }
    pub(in crate::session) fn validate_capture(
        &self,
        anchor: &CaptureAnchor,
        operation: &str,
        events: &[ShoreEvent],
    ) -> Result<()> {
        self.validate()?;
        c4::validate_capture_prefix(
            &self.root,
            &self.authority,
            &self.request,
            &self.actor,
            anchor,
            operation,
            events,
        )?;
        self.validate()
    }
    fn open(
        repo: &Path,
        request: &str,
        actor: &str,
        provision: bool,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        owner::require_quiescent()?;
        COMMAND.with(|slot| {
            let state = slot.borrow();
            let state = state.as_ref().ok_or_else(|| refuse("command ended"))?;
            if state.binding.is_some() {
                return Err(refuse("overlapping event admission"));
            }
            Ok(())
        })?;
        #[cfg(windows)]
        let repository = native::repository_root(repo)?;
        let common = CommonDirPaths::resolve(repo)?;
        #[cfg(windows)]
        let common_handle = {
            use crate::session::store::family_topology::ntfs;
            // The caller must name the ordinary worktree root. Retain its physical
            // .git child before the first possible creation of a clone lock.
            let dot_git = ntfs::open(&repo.join(".git"), true, true, false)?;
            let discovered = ntfs::open(common.common_dir(), true, false, false)?;
            if file_identity(&dot_git)? != file_identity(&discovered)? {
                return Err(refuse(
                    "Windows capture requires a clone-local Git common directory",
                ));
            }
            repository.validate_live()?;
            dot_git
        };
        let clone = Rc::new(
            if provision {
                CloneBindingGuard::try_acquire(common.common_dir())?
            } else {
                CloneBindingGuard::try_acquire_existing(common.common_dir())?
            }
            .ok_or_else(|| {
                ShoreError::Message("clone_binding_busy; retry original operation".into())
            })?,
        );
        let resolved = resolve_owned_change_store(repo, &clone, common.common_dir())?;
        if resolved.store_dir() != common.store_dir() {
            return Err(refuse(
                "private development entry admits clone-local disposable stores only",
            ));
        }
        clone.validate(common.common_dir())?;
        let canonical = resolved.store_dir().to_path_buf();
        #[cfg(windows)]
        let pinned_store = {
            use std::os::windows::io::AsHandle as _;

            use crate::session::store::family_topology::ntfs;
            // Only the operator provisions the protected, disposable store root.
            let file = ntfs::open(&canonical, true, true, false)?;
            ntfs::require_fixed_ntfs(&file)?;
            native::windows_acl::borrowed_private_descriptor(
                file.as_handle(),
                &canonical,
                native::private_acl::Kind::Root,
            )?;
            if file_identity(&common_handle)?
                != file_identity(
                    clone
                        .retained_directories()
                        .last()
                        .ok_or_else(|| refuse("missing Git common directory"))?
                        .1,
                )?
            {
                return Err(refuse("Git common directory changed"));
            }
            common_handle.sync_all().map_err(io)?;
            file
        };
        #[cfg(target_os = "macos")]
        match fs::symlink_metadata(&canonical) {
            Ok(_) => {}
            Err(error) if provision && error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&canonical).map_err(io)?;
                File::open(common.common_dir())
                    .and_then(|file| file.sync_all())
                    .map_err(io)?;
            }
            Err(error) => return Err(io(error)),
        }
        #[cfg(target_os = "macos")]
        let repository =
            native::read_root(crate::paths::RepositoryPaths::resolve(repo)?.worktree_root())?;
        let root = native::physical_root(&canonical)?;
        let canonical = native::root_snapshot(&root)?.canonical;
        #[cfg(windows)]
        if file_identity(&pinned_store)? != file_identity(native::retained_root_file(&root)?)? {
            return Err(refuse("physical store root changed during admission"));
        }
        #[cfg(windows)]
        let named_authority = crate::session::store::family_topology::ntfs::open(
            &canonical.join("authority.writer.lock"),
            false,
            provision,
            provision,
        )?;
        #[cfg(target_os = "macos")]
        let named_authority =
            open_identity_path(&canonical.join("authority.writer.lock"), false, provision)?;
        let witness = file_identity(&named_authority)?;
        root.validate_live()?;
        let authority = acquire_existing(
            &canonical,
            Instant::now() + Duration::from_secs(2),
            cancelled,
        )?;
        if authority.physical_lock_identity()? != witness {
            return Err(refuse("authority changed across acquisition"));
        }
        clone.validate(common.common_dir())?;
        root.validate_live()?;
        let binding = BindingScope::install(clone.clone(), common.common_dir(), &canonical)?;
        // No fallible call occurs between installing cleanup and owning it.
        let value = Self {
            _binding: binding,
            #[cfg(windows)]
            prepared_directories: Vec::new(),
            #[cfg(windows)]
            _pinned_store: pinned_store,
            authority,
            named_authority,
            root,
            repository,
            clone,
            common: common.common_dir().to_path_buf(),
            canonical,
            request: request.to_owned(),
            actor: actor.to_owned(),
            profile: resolved.derived_access_profile(),
        };
        value.validate()?;
        Ok(value)
    }
    #[cfg(windows)]
    pub(in crate::session) fn with_preparation_directories(
        mut self,
        capture: bool,
    ) -> Result<Self> {
        use crate::session::store::family_topology::ntfs;
        let paths: &[&str] = if capture {
            &["operations", "artifacts", "artifacts/objects"]
        } else {
            &["operations"]
        };
        for leaf in paths {
            let path = self.canonical.join(leaf);
            match fs::create_dir(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(io(error)),
            }
            self.prepared_directories
                .push(ntfs::open(&path, true, false, false)?);
        }
        Ok(self)
    }

    pub(in crate::session) fn sync_preparation(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let directory = fs::symlink_metadata(path).map_err(io)?.is_dir();
        let file = barrier_handle(path, directory)?;
        file.sync_all().map_err(io)?;
        if file_identity(&file)? != file_identity(&open_identity_path(path, directory, false)?)? {
            return Err(refuse("capture preparation object changed during flush"));
        }
        self.validate()
    }

    pub(in crate::session) fn store_dir(&self) -> &Path {
        &self.canonical
    }
    pub(in crate::session) fn validate(&self) -> Result<()> {
        self.clone.validate(&self.common)?;
        self.repository.validate_live()?;
        self.root.validate_live()?;
        self.authority.validate_physical_root(&self.canonical)?;
        if file_identity(&self.named_authority)? != self.authority.physical_lock_identity()? {
            return Err(refuse("authority identity changed"));
        }
        Ok(())
    }
    fn immutable_binding(&self) -> Result<ImmutableBinding> {
        self.validate()?;
        let evidence = enrollment::RetainedEvidence::capture_before_sql(
            &self.root,
            &self.authority,
            enrollment::EvidenceStage::Reconcile,
            &self.request,
            &self.actor,
        )?;
        let bindings = evidence.inputs().bindings()?;
        let mut clone = self
            .clone
            .retained_directories()
            .map(|(path, file)| Ok((path.to_path_buf(), file_identity(file)?)))
            .collect::<Result<Vec<_>>>()?;
        clone.push((
            self.common.join("pointbreak.link.lock"),
            file_identity(self.clone.retained_lock())?,
        ));
        let repository = native::root_snapshot(&self.repository)?;
        let controls = [
            self.common.join("pointbreak.link.json"),
            repository.canonical.join(".pointbreak"),
            repository.canonical.join(".pointbreak/store.json"),
            repository.canonical.join(".pointbreak/store.local.json"),
        ]
        .into_iter()
        .map(|path| {
            let value = optional_object(&path)?;
            Ok((path, value))
        })
        .collect::<Result<Vec<_>>>()?;
        let value = ImmutableBinding {
            root: native::root_snapshot(&self.root)?,
            repository,
            clone,
            controls,
            authority: self.authority.physical_lock_identity()?,
            enrollment: sha256_json_hex(&serde_json::json!([
                bindings.selection,
                bindings.baseline,
                bindings.pair
            ]))?,
            members: evidence
                .members()
                .iter()
                .filter(|m| m.progress_identity())
                .map(|m| {
                    (
                        m.role(),
                        m.path().to_path_buf(),
                        m.identity(),
                        m.content_sha256(),
                    )
                })
                .collect(),
        };
        evidence.validate_live()?;
        self.validate()?;
        Ok(value)
    }
    /// Freeze only detached inputs, then release preparation's entire admission.
    pub(in crate::session) fn finish_preparation(
        self,
        repo: &Path,
        operation: &str,
        events: &[ShoreEvent],
        files: &[PathBuf],
        barriers: &[PathBuf],
        capture_anchor: Option<CaptureAnchor>,
    ) -> Result<()> {
        let frozen = files
            .iter()
            .map(|path| {
                let relative = path
                    .strip_prefix(&self.canonical)
                    .map_err(|_| refuse("prepared file outside store"))?
                    .to_path_buf();
                Ok((relative, frozen_file(path)?))
            })
            .collect::<Result<Vec<_>>>()?;
        let barriers = barriers
            .iter()
            .map(|path| {
                let relative = path
                    .strip_prefix(&self.canonical)
                    .map_err(|_| refuse("barrier outside store"))?
                    .to_path_buf();
                let directory = fs::symlink_metadata(path).map_err(io)?.is_dir();
                let file = open_identity_path(path, directory, false)?;
                Ok((relative, directory, file_identity(&file)?))
            })
            .collect::<Result<Vec<_>>>()?;
        // On Windows, pin the containing names before opening their children.
        #[cfg(windows)]
        let barriers = {
            let mut barriers = barriers;
            barriers.sort_by_key(|(path, directory, _)| (!*directory, path.components().count()));
            barriers
        };
        let prepared = Rc::new(PreparedOperation {
            repo: repo.to_path_buf(),
            store: self.canonical.clone(),
            request: self.request.clone(),
            actor: self.actor.clone(),
            profile: self.profile,
            operation: operation.to_owned(),
            events: events.to_vec(),
            capture_anchor,
            binding: self.immutable_binding()?,
            files: frozen,
            barriers,
            cancelled: AtomicBool::new(false),
        });
        COMMAND.with(|slot| {
            let mut state = slot.borrow_mut();
            let state = state.as_mut().ok_or_else(|| refuse("command ended"))?;
            if state.prepared.is_some() {
                return Err(refuse("operation already prepared"));
            }
            state.prepared = Some(prepared);
            Ok(())
        })
        // self drops here, including both clone owners, before any batch opens.
    }
}
fn io(error: std::io::Error) -> ShoreError {
    ShoreError::Message(error.to_string())
}
fn barrier_handle(path: &Path, directory: bool) -> Result<File> {
    #[cfg(windows)]
    return crate::session::store::family_topology::ntfs::open(path, directory, true, false);
    #[cfg(target_os = "macos")]
    open_identity_path(path, directory, false)
}

fn acquire_existing(
    root: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<StoreAuthorityLock> {
    let check = || {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            Err(refuse(
                "authority admission cancelled or deadline exhausted",
            ))
        } else {
            Ok(())
        }
    };
    loop {
        check()?;
        if let Some(guard) = StoreAuthorityLock::try_acquire_existing(root)? {
            if guard.is_reentrant() {
                return Err(refuse("reentrant event authority refused"));
            }
            check()?;
            return Ok(guard);
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(2)),
        );
    }
}

type MemberIdentity = (
    enrollment::EvidenceRole,
    PathBuf,
    Option<PhysicalFileIdentity>,
    Option<String>,
);
type ObjectIdentity = (PhysicalFileIdentity, Option<String>);
#[derive(PartialEq, Eq)]
struct ImmutableBinding {
    root: native::RootSnapshot,
    repository: native::RootSnapshot,
    clone: Vec<(PathBuf, PhysicalFileIdentity)>,
    controls: Vec<(PathBuf, Option<ObjectIdentity>)>,
    authority: PhysicalFileIdentity,
    enrollment: String,
    members: Vec<MemberIdentity>,
}
#[derive(PartialEq, Eq)]
struct FrozenFile {
    identity: PhysicalFileIdentity,
    length: u64,
    sha256: String,
}
fn frozen_file(path: &Path) -> Result<FrozenFile> {
    let file = open_identity_path(path, false, false)?;
    let length = file.metadata().map_err(io)?.len();
    let identity = file_identity(&file)?;
    let mut bytes = Vec::new();
    (&file)
        .take(
            length
                .checked_add(1)
                .ok_or_else(|| refuse("file length overflow"))?,
        )
        .read_to_end(&mut bytes)
        .map_err(io)?;
    if bytes.len() as u64 != length
        || file_identity(&file)? != identity
        || file.metadata().map_err(io)?.len() != length
    {
        return Err(refuse("prepared file changed while reading"));
    }
    Ok(FrozenFile {
        identity,
        length,
        sha256: sha256_bytes_hex(&bytes),
    })
}
fn optional_object(path: &Path) -> Result<Option<ObjectIdentity>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(Some((
            file_identity(&open_identity_path(path, true, false)?)?,
            None,
        ))),
        Ok(_) => {
            let file = frozen_file(path)?;
            Ok(Some((file.identity, Some(file.sha256))))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io(error)),
    }
}

// This object contains no guard, file, native owner, connection or publication permit.
pub(in crate::session) struct PreparedOperation {
    repo: PathBuf,
    store: PathBuf,
    request: String,
    actor: String,
    profile: DerivedAccessProfile,
    operation: String,
    events: Vec<ShoreEvent>,
    capture_anchor: Option<CaptureAnchor>,
    binding: ImmutableBinding,
    files: Vec<(PathBuf, FrozenFile)>,
    barriers: Vec<(PathBuf, bool, PhysicalFileIdentity)>,
    cancelled: AtomicBool,
}
type AppendResult = (EventWriteOutcome, bool, ConsumerAcknowledgement);
#[derive(Default)]
struct InvocationProgress {
    next: usize,
    stopped: bool,
    last: Option<AppendResult>,
}
impl InvocationProgress {
    fn observe(&mut self, result: &Result<AppendResult>) {
        match result {
            Ok((_, finalized, _)) => {
                self.stopped |= !finalized;
                self.next += usize::from(*finalized);
            }
            Err(_) => self.stopped = true,
        }
    }
}
pub(in crate::session) fn prepared_for(store: &Path) -> Result<Option<Rc<PreparedOperation>>> {
    COMMAND.with(|slot| {
        let state = slot.borrow();
        let Some(state) = state.as_ref() else {
            return Ok(None);
        };
        let prepared = state
            .prepared
            .as_ref()
            .ok_or_else(|| refuse("operation not prepared"))?;
        if prepared.store != store || state.binding.is_some() || state.progress.stopped {
            return Err(refuse(
                "enrolled batch store, lifetime or stopped operation mismatch",
            ));
        }
        Ok(Some(prepared.clone()))
    })
}
pub(in crate::session) fn take_append_result() -> Result<AppendResult> {
    COMMAND.with(|slot| {
        slot.borrow_mut()
            .as_mut()
            .and_then(|s| s.progress.last.take())
            .ok_or_else(|| refuse("missing actual append result"))
    })
}
pub(in crate::session) fn record_prepared(
    operation: &Rc<PreparedOperation>,
    event: &ShoreEvent,
) -> Result<crate::session::acknowledgement::EventWriteAcknowledgement> {
    let result = (|| {
        COMMAND.with(|slot| {
            let state = slot.borrow();
            let state = state.as_ref().ok_or_else(|| refuse("command ended"))?;
            if state.progress.stopped
                || state.binding.is_some()
                || !state
                    .prepared
                    .as_ref()
                    .is_some_and(|current| Rc::ptr_eq(current, operation))
                || operation.events.get(state.progress.next) != Some(event)
            {
                return Err(refuse("event is not the next prepared operation record"));
            }
            Ok(())
        })?;
        let scope = Consumer::open(
            &operation.repo,
            &operation.request,
            &operation.actor,
            false,
            &operation.cancelled,
        )?;
        if scope.profile != operation.profile || scope.immutable_binding()? != operation.binding {
            return Err(refuse(
                "prepared operation physical or enrollment binding changed",
            ));
        }
        if let Some(anchor) = &operation.capture_anchor {
            scope.validate_capture(anchor, &operation.operation, &operation.events)?;
        }
        // Check parent objects before reading any frozen payload, then retain
        // these freshly admitted handles through their durability barriers.
        let barriers = operation
            .barriers
            .iter()
            .map(|(relative, directory, identity)| {
                let file = barrier_handle(&scope.canonical.join(relative), *directory)?;
                if file_identity(&file)? != *identity {
                    return Err(refuse("preparation barrier object changed"));
                }
                Ok(file)
            })
            .collect::<Result<Vec<_>>>()?;
        for (relative, expected) in &operation.files {
            if frozen_file(&scope.canonical.join(relative))? != *expected {
                return Err(refuse("original signed plan or artifact changed"));
            }
        }
        #[cfg(windows)]
        for file in barriers.iter().rev() {
            file.sync_all().map_err(io)?;
        }
        #[cfg(target_os = "macos")]
        for file in &barriers {
            file.sync_all().map_err(io)?;
        }
        scope.validate()?;
        let (result, attempt) = c4::append_planned(
            &scope.root,
            &scope.authority,
            &scope.request,
            &scope.actor,
            &operation.operation,
            c4::prepare(event.clone())?,
        )?;
        scope.validate()?;
        let outcome = result
            .outcome
            .ok_or_else(|| refuse("append returned no authority outcome"))?;
        let acknowledgement = ConsumerAcknowledgement::new(
            scope.profile,
            outcome,
            result.finalized,
            attempt,
            result.head,
            result.detail,
        );
        Ok((outcome, result.finalized, acknowledgement))
        // Scope and its binding drop before result handling or a diagnostic gap.
    })();
    COMMAND.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            state.progress.observe(&result);
        }
    });
    if result.is_err() {
        // The explicit diagnostic can also prove cleanup while the failed
        // command remains alive, with its invocation-wide stop already set.
        event_gap()?;
    }
    let (outcome, finalized, acknowledgement) = result?;
    let diagnostic = serde_json::to_string(&acknowledgement)?;
    let public = crate::session::acknowledgement::EventWriteAcknowledgement {
        outcome,
        derived: acknowledgement.derived.clone(),
        diagnostics: acknowledgement
            .detail
            .as_ref()
            .map(|detail| crate::session::ProjectionDiagnostic {
                code: "append_settlement_unavailable".into(),
                message: detail.clone(),
            })
            .into_iter()
            .collect(),
    };
    COMMAND.with(|slot| {
        let mut state = slot.borrow_mut();
        let state = state.as_mut().ok_or_else(|| refuse("command ended"))?;
        state.diagnostic = Some(diagnostic);
        state.progress.last = Some((outcome, finalized, acknowledgement));
        Ok::<(), ShoreError>(())
    })?;
    event_gap()?;
    Ok(public)
}

// Explicit private caller control; no owner can be acquired through this input.
// The actual batch remains on the stack while its completed event owns no handles.
#[cfg(windows)]
fn event_gap() -> Result<()> {
    COMMAND.with(|slot| {
        if slot.borrow().as_ref().is_some_and(|s| s.step_events) {
            return Err(refuse("unsupported event stepping"));
        }
        Ok(())
    })
}

#[cfg(target_os = "macos")]
fn event_gap() -> Result<()> {
    let step = COMMAND.with(|slot| {
        let state = slot.borrow();
        state
            .as_ref()
            .filter(|s| s.step_events)
            .map(|s| serde_json::json!({"record":s.progress.next,"stopped":s.progress.stopped}))
    });
    let Some(step) = step else { return Ok(()) };
    owner::require_quiescent()?;
    eprintln!("private-change-step: {step}");
    let mut poll = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one live stack pollfd, synchronous main thread, bounded diagnostic wait.
    let ready = unsafe { libc::poll(&mut poll, 1, 30_000) };
    let mut byte = [0];
    if ready != 1 || std::io::stdin().read_exact(&mut byte).is_err() || byte != *b"\n" {
        COMMAND.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.progress.stopped = true;
            }
        });
        return Err(refuse("event-gap control closed or timed out"));
    }
    Ok(())
}

// Private process cuts run only after the corresponding SQL owner has finished.
pub(super) fn boundary(at: &str) -> Result<()> {
    let cut = COMMAND.with(|slot| slot.borrow().as_ref().and_then(|s| s.cut));
    if cut == Some(at) {
        owner::require_quiescent()?;
        // SAFETY: only the audited disposable command can install this control;
        // C4 has closed its SQL owner at the durable boundary.
        unsafe { libc::_exit(79) }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invocation_stop_survives_partial_unknown_and_later_success() {
        for profile in [
            DerivedAccessProfile::Off,
            DerivedAccessProfile::SqliteWalBodylessV1,
        ] {
            let result = |finalized| {
                Ok((
                    EventWriteOutcome::Created,
                    finalized,
                    ConsumerAcknowledgement::new(
                        profile,
                        EventWriteOutcome::Created,
                        finalized,
                        "a".repeat(64),
                        finalized.then_some(1),
                        None,
                    ),
                ))
            };
            let mut progress = InvocationProgress::default();
            progress.observe(&result(true));
            assert_eq!(progress.next, 1);
            assert!(!progress.stopped);
            let partial = result(false);
            assert_eq!(
                partial.as_ref().unwrap().2.derived,
                DerivedWriteAcknowledgementV1::unavailable()
            );
            progress.observe(&partial);
            assert_eq!(progress.next, 1);
            assert!(progress.stopped);
            progress.observe(&result(true));
            assert!(
                progress.stopped,
                "a second batch must not clear the command stop"
            );
            let mut unknown = InvocationProgress::default();
            unknown.observe(&Err(refuse("unknown publication")));
            assert_eq!(unknown.next, 0);
            assert!(unknown.stopped);
        }
    }

    #[test]
    fn existing_authority_admission_refuses_missing_reentry_and_cancel() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("missing");
        assert!(
            acquire_existing(
                &root,
                Instant::now() + Duration::from_secs(1),
                &AtomicBool::new(false)
            )
            .is_err()
        );
        assert!(!root.exists());
        fs::create_dir(&root).unwrap();
        assert!(
            acquire_existing(
                &root,
                Instant::now() + Duration::from_secs(1),
                &AtomicBool::new(false)
            )
            .is_err()
        );
        assert!(!root.join("authority.writer.lock").exists());
        let outer = StoreAuthorityLock::acquire(&root).unwrap();
        assert!(
            acquire_existing(
                &root,
                Instant::now() + Duration::from_secs(1),
                &AtomicBool::new(false)
            )
            .is_err()
        );
        drop(outer);
        assert!(
            acquire_existing(
                &root,
                Instant::now() + Duration::from_secs(1),
                &AtomicBool::new(true)
            )
            .is_err()
        );
        assert!(acquire_existing(&root, Instant::now(), &AtomicBool::new(false)).is_err());
        let guard = acquire_existing(
            &root,
            Instant::now() + Duration::from_secs(1),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(!guard.is_reentrant());
    }

    #[test]
    fn change_consumer_requires_owner_before_repository_resolution() {
        let parent = tempfile::tempdir().unwrap();
        let repo = parent.path().join("must-not-exist");
        let signer = crate::crypto::TestEd25519Signer::from_seed([73; 32]);
        let result = Consumer::begin(&repo, &signer, Writer::shore_local("test"));
        let error = match result {
            Ok(_) => panic!("safe library caller admitted"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("owned_process_required"));
        assert!(!repo.exists());
    }
}
