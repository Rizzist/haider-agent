//! Effect normalization, permission evaluation, and lifecycle journaling.
//!
//! Owned invariants:
//! - **Four-phase effect law.** Every completed effect journals `Intent` →
//!   `Authorized` → `Dispatched` → `Outcome`, in that order; each phase is
//!   appended through the [`JournalSink`] before the next step runs, and a
//!   failed append halts the effect. A single atomic terminal claim makes
//!   competing writers no-ops, so at most one `Outcome` can land per effect.
//! - **Owned terminalization.** Filesystem apply finalizers are registered with
//!   the broker. Orderly shutdown calls [`EffectBroker::close`], which never
//!   drops a finalizer: it drains all registered work, reconciles every
//!   remaining `Dispatched` effect to [`EffectOutcome::Unknown`], and surfaces
//!   unobserved errors. Dropping a terminal claim before its broker-owned
//!   append starts re-arms the effect; once started, caller cancellation cannot
//!   sever append from settlement. Process death is the W3 crash-recovery
//!   seam: durable `Dispatched` phases without a terminal phase are reconciled
//!   at startup by journaling `Unknown` (see [`EffectBroker::journal_unknown`]).
//! - **Sole journal handle contract.** A [`JournalSink`] value supplied to a
//!   broker must be the sole handle to its underlying journal. The open trait
//!   cannot make two sink values over shared storage unrepresentable; creating
//!   them is a protocol violation. Production construction consumes the store
//!   handle by value. The cross-process defense is the profile store's
//!   single-opener exclusion (advisory profile lock: one open store per
//!   profile) plus `worker_generation` identity stamped per store-open —
//!   envelopes carry which generation wrote them; commit-time stale-generation
//!   REJECTION is not implemented today and would be an additional guard.
//! - **Digest-bound one-shot approvals.** `args_digest` is BLAKE3 over
//!   canonical (recursively key-sorted) argument JSON — never a tool name.
//!   Approve-once binds class + exact digest. Session grants are reconstructed
//!   by the daemon from the durable menu answer. Filesystem grants remain
//!   class-scoped; process grants are exact command-shape scoped and a
//!   class-wide `ProcessExec` grant is rejected.
//! - **Intent-bound authorization.** Lifecycle state retains the complete
//!   journaled intent. Authorization and later transitions accept that intent,
//!   and reject a reused effect id whose digest or other fields differ.
//! - **Explicit deny wins** over every form of approval. `Dispatched`/`Outcome`
//!   can only follow an `Allow` authorization (enforced by `require_state`).
//! - The journal sink never leaves the broker. Tests inspect a broker-owned,
//!   read-only snapshot of successfully appended phases instead of recovering
//!   or mutating the sink.
//! - **Crash-consistent file freshness.** A terminal outcome may carry one
//!   workspace-relative file digest. The shared broker state reduces it only
//!   after the outcome append succeeds; daemon reconstruction replays those
//!   same session-scoped outcomes before the next turn creates its dispatcher.

use crate::checkpoint::{CheckpointCapture, FreezeCheckpointInput, freeze_checkpoint};
use crate::filesystem::CasSink;
use crate::process::ProcessRegistry;
use crate::workspace_receipt::{WorkspaceReceiptLease, WorkspaceReceiptTracker};
use crate::{ComputerCancelToken, MobileCancelToken, ToolError, ToolResult};
use async_trait::async_trait;
use haider_protocol::EventPayload;
use haider_protocol::checkpoint::CheckpointRecorded;
use haider_protocol::effect::{
    AuthorizationSource, AuthorizationVerdict, EffectClass, EffectIntent, EffectOutcome,
    EffectPhase, FileFreshness, WorkspaceMutation,
};
use haider_protocol::ids::{ArtifactRef, EffectId, MenuId, SessionId, WorkspaceRevision};
use haider_protocol::menu::{DecisionKind, Menu, MenuAnswer, MenuKind, MenuOption, MenuScope};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

/// Port through which the actor will durably envelope effect payloads.
///
/// The broker deliberately supplies a typed [`EventPayload::Effect`], while
/// the actor remains responsible for session identity, fencing, sequence, and
/// durable-before-visible publication.
///
/// A sink value must be the sole handle to its underlying journal. Boxing this
/// open trait does not enforce that law: constructing two values over the same
/// journal is a protocol violation. Production adapters must consume their
/// store handle by value. The underlying profile store enforces single-opener
/// exclusion (advisory profile lock) and stamps `worker_generation` identity
/// per open; it does not reject stale-generation commits at append time.
///
/// Each append is transactional. `Err` guarantees that no part of `payload`
/// became durable. More strongly, an append future dropped or unwound before
/// returning MUST NOT have committed any part of `payload`: durability must be
/// the final act before the future returns `Ready`. The production SQLite
/// transaction naturally provides this boundary; test doubles must gate or
/// fail before recording and must not commit and then yield.
#[async_trait]
pub trait JournalSink: Send {
    async fn append(&mut self, payload: EventPayload) -> ToolResult<()>;

    /// Sequence assigned to the last dispatch batch. Zero means no known
    /// position, so delivery cannot establish freshness.
    fn dispatch_sequence(&self) -> u64 {
        0
    }

    /// Appends an ordered group of payloads before the caller may act on the
    /// final one. Production sinks should commit the group atomically. The
    /// sequential default remains safe for simple embedders and test doubles:
    /// an error before the final `Dispatched` payload prevents the effect from
    /// executing, while a durable final payload retains the ordinary startup
    /// recovery boundary.
    async fn append_batch(&mut self, payloads: Vec<EventPayload>) -> ToolResult<()> {
        for payload in payloads {
            self.append(payload).await?;
        }
        Ok(())
    }

    /// Declares support for committing an outcome/checkpoint pair atomically.
    /// The broker checks this before a filesystem worker can mutate bytes.
    fn supports_checkpoint_batches(&self) -> bool {
        false
    }

    /// Declares support for the journal-owned checkpoint CAS fallback used by
    /// the compatibility mutation entry points that do not receive a CAS.
    fn supports_checkpoint_artifacts(&self) -> bool {
        false
    }

    /// Durably freezes one checkpoint pre-image and returns its content
    /// address. A successful return promises that a later restore can resolve
    /// the artifact independently of this sink value.
    async fn put_checkpoint_artifact(&mut self, _bytes: &[u8]) -> ToolResult<ArtifactRef> {
        Err(ToolError::cas(
            "journal sink does not support checkpoint artifact storage",
        ))
    }

    /// Appends a terminal mutation outcome and its checkpoint as one durable
    /// unit. Implementations that cannot make the pair atomic must fail before
    /// recording either payload; a sequential fallback could strand a durable
    /// outcome without the checkpoint required to reverse it.
    async fn append_checkpointed(
        &mut self,
        _outcome: EventPayload,
        _checkpoint: EventPayload,
    ) -> ToolResult<()> {
        Err(ToolError::journal(
            "journal sink does not support atomic checkpoint batches",
        ))
    }
}

/// Effects reconciled during an orderly broker shutdown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectBrokerCloseReport {
    pub reconciled_effects: Vec<EffectId>,
    pub leaked_processes: Vec<String>,
}

/// An orderly close that observed errors after retaining its successful work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectBrokerCloseError {
    pub report: EffectBrokerCloseReport,
    pub errors: Vec<ToolError>,
}

impl std::fmt::Display for EffectBrokerCloseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.errors.len() == 1 {
            return write!(formatter, "{}", self.errors[0]);
        }
        write!(
            formatter,
            "effect broker close observed multiple errors: {}",
            self.errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        )
    }
}

impl std::error::Error for EffectBrokerCloseError {}

/// An operation that can be reduced to the protocol's permission key.
pub trait EffectOperation {
    fn effect_class(&self) -> EffectClass;
    fn summary(&self) -> String;
    fn arguments(&self) -> ToolResult<Value>;

    /// Human-readable, bounded facts shown before an `Ask` operation may
    /// dispatch. Implementations should identify the target and the proposed
    /// mutation; authorization never relies on this display text.
    fn approval_preview(&self) -> Vec<String> {
        vec![self.summary()]
    }

    /// Optional structured review shown inside the ordinary permission menu.
    /// Producers must redact file content before returning it.
    fn file_review_recipe(&self) -> Option<FileReviewRecipe> {
        None
    }

    /// Returns the arguments used for authorization after resolving any
    /// workspace-relative values. Non-filesystem operations use their regular
    /// arguments; filesystem operations override this to bind canonical paths.
    fn canonical_arguments(&self, _workspace_root: &Path) -> ToolResult<Value> {
        self.arguments()
    }

    fn workspace_revision(&self) -> Option<WorkspaceRevision> {
        None
    }
}

/// Deferred inputs for a permission diff. Keeping this as a recipe is a
/// security property: target contents are read only after policy selected
/// `Ask`, never while normalizing an effect that lockdown will deny.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileReviewRecipe {
    Edit {
        path: PathBuf,
        edits: Vec<FileReviewEdit>,
    },
    Write {
        path: PathBuf,
        content: String,
    },
}

#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileReviewEdit {
    pub old: String,
    pub new: String,
    pub replace_all: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    Ask,
    Deny { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlwaysAllowRule {
    pub class: EffectClass,
    pub args_digest: String,
}

/// Durable scope of an approve-for-session grant.
///
/// A command shape is the canonical process argument digest: exact shell
/// program bytes + canonical cwd + sorted environment allowlist. The call id
/// is deliberately absent. This is narrower than executable-name or parsed
/// argv scopes and cannot collapse shell quoting/whitespace with different
/// semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionGrantScope {
    Class,
    CommandShape { args_digest: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionGrant {
    pub class: EffectClass,
    pub scope: SessionGrantScope,
}

/// Public names used by clients when describing the two menu-minted class
/// grants. Authority still comes only from durable permission-menu facts.
pub const ALLOW_SCREEN_SESSION_GRANT: &str = "allow_screen";
pub const ALLOW_SCREEN_CONTROL_SESSION_GRANT: &str = "allow_screen_control";

impl SessionGrant {
    pub fn for_effect(class: EffectClass, args_digest: impl Into<String>) -> Self {
        let scope = if matches!(
            class,
            EffectClass::ProcessExec | EffectClass::RemoteExecution
        ) {
            SessionGrantScope::CommandShape {
                args_digest: args_digest.into(),
            }
        } else {
            SessionGrantScope::Class
        };
        Self { class, scope }
    }

    /// Resolves the stable CU-2 grant names used by clients and policy
    /// configuration. These still enter authority only after the daemon has
    /// reduced a durable permission-menu answer.
    pub fn for_computer_name(name: &str) -> ToolResult<Self> {
        let class = match name {
            ALLOW_SCREEN_SESSION_GRANT => EffectClass::ScreenObserve,
            ALLOW_SCREEN_CONTROL_SESSION_GRANT => EffectClass::ScreenControl,
            _ => {
                return Err(ToolError::invalid_argument(format!(
                    "unknown computer session grant `{name}`"
                )));
            }
        };
        Ok(Self {
            class,
            scope: SessionGrantScope::Class,
        })
    }

    #[must_use]
    pub fn computer_name(&self) -> Option<&'static str> {
        if self.scope != SessionGrantScope::Class {
            return None;
        }
        match self.class {
            EffectClass::ScreenObserve => Some(ALLOW_SCREEN_SESSION_GRANT),
            EffectClass::ScreenControl => Some(ALLOW_SCREEN_CONTROL_SESSION_GRANT),
            _ => None,
        }
    }

    fn matches(&self, intent: &EffectIntent) -> bool {
        if self.class != intent.class {
            return false;
        }
        match &self.scope {
            SessionGrantScope::Class => true,
            SessionGrantScope::CommandShape { args_digest } => args_digest == &intent.args_digest,
        }
    }
}

#[derive(Debug, Clone)]
struct DenyRule {
    class: EffectClass,
    reason: String,
}

/// Permission policy keyed by normalized effect class.
///
/// Classes absent from all three lists default to `Ask`. An autonomous caller
/// may promote that final Ask to Allow. Overlaps are resolved conservatively:
/// hard/explicit deny, exact always-allow, session/class allow, autonomous
/// Ask promotion, Ask.
#[derive(Debug, Clone, Default)]
pub struct PermissionPolicy {
    /// Immutable daemon ceilings. User answers and session grants are
    /// evaluated only after these rules, and `set` never removes them.
    hard_denylist: Vec<DenyRule>,
    allowlist: Vec<EffectClass>,
    asklist: Vec<EffectClass>,
    denylist: Vec<DenyRule>,
    always_allow: Vec<AlwaysAllowRule>,
    session_allow: Vec<SessionGrant>,
    auto_allow_asks: bool,
}

impl PermissionPolicy {
    pub fn new(
        allowlist: Vec<EffectClass>,
        asklist: Vec<EffectClass>,
        denylist: Vec<EffectClass>,
    ) -> Self {
        let mut policy = Self {
            allowlist,
            asklist,
            ..Self::default()
        };
        for class in denylist {
            policy.deny(class, "denied by policy");
        }
        policy
    }

    /// Reclassifies `class`, keeping it in at most one of the three lists.
    /// Digest-bound always-allow rules for the class are left intact; deny
    /// still beats them at decision time.
    pub fn set(&mut self, class: EffectClass, decision: PolicyDecision) {
        self.remove_class(&class);
        match decision {
            PolicyDecision::Allow => self.allowlist.push(class),
            PolicyDecision::Ask => self.asklist.push(class),
            PolicyDecision::Deny { reason } => self.denylist.push(DenyRule { class, reason }),
        }
    }

    pub fn allow(&mut self, class: EffectClass) {
        self.set(class, PolicyDecision::Allow);
    }

    pub fn ask(&mut self, class: EffectClass) {
        self.set(class, PolicyDecision::Ask);
    }

    pub fn deny(&mut self, class: EffectClass, reason: impl Into<String>) {
        self.set(
            class,
            PolicyDecision::Deny {
                reason: reason.into(),
            },
        );
    }

    /// Installs a daemon capability ceiling that no user Allow can lift.
    pub fn hard_deny(&mut self, class: EffectClass, reason: impl Into<String>) {
        self.hard_denylist.retain(|rule| rule.class != class);
        self.hard_denylist.push(DenyRule {
            class,
            reason: reason.into(),
        });
    }

    /// Resolves every otherwise-unanswered Ask to ordinary Allow. Explicit
    /// deny rules and daemon hard denies are evaluated first and still win.
    pub fn auto_allow_asks(&mut self) {
        self.auto_allow_asks = true;
    }

    pub fn always_allow(&mut self, intent: &EffectIntent) {
        let rule = AlwaysAllowRule {
            class: intent.class.clone(),
            args_digest: intent.args_digest.clone(),
        };
        if !self.always_allow.contains(&rule) {
            self.always_allow.push(rule);
        }
    }

    pub fn always_allow_rules(&self) -> &[AlwaysAllowRule] {
        &self.always_allow
    }

    /// Adds a durable-menu-derived class grant. Local and remote execution are
    /// deliberately refused here: shell session grants must use
    /// [`SessionGrantScope::CommandShape`].
    pub fn allow_for_session(&mut self, class: EffectClass) -> ToolResult<()> {
        self.allow_session_grant(SessionGrant {
            class,
            scope: SessionGrantScope::Class,
        })
    }

    /// Adds a reconstructed session grant after validating that local or
    /// remote execution can never become class-wide.
    pub fn allow_session_grant(&mut self, grant: SessionGrant) -> ToolResult<()> {
        if matches!(
            grant.class,
            EffectClass::ProcessExec | EffectClass::RemoteExecution
        ) && grant.scope == SessionGrantScope::Class
        {
            return Err(ToolError::invalid_argument(
                "class-wide local or remote execution session grants are forbidden",
            ));
        }
        if !self.session_allow.contains(&grant) {
            self.session_allow.push(grant.clone());
        }
        // A durable control grant necessarily permits the harmless
        // observations needed to operate against the current screen. Keep the
        // implication on the ALLOW path only: explicit deny rules are checked
        // first and ScreenObserve never widens to ScreenControl.
        if grant.class == EffectClass::ScreenControl {
            let observe = SessionGrant {
                class: EffectClass::ScreenObserve,
                scope: SessionGrantScope::Class,
            };
            if !self.session_allow.contains(&observe) {
                self.session_allow.push(observe);
            }
        }
        Ok(())
    }

    pub fn session_allowlist(&self) -> &[SessionGrant] {
        &self.session_allow
    }

    pub fn allowlist(&self) -> &[EffectClass] {
        &self.allowlist
    }

    pub fn asklist(&self) -> &[EffectClass] {
        &self.asklist
    }

    pub fn denylist(&self) -> impl Iterator<Item = &EffectClass> {
        self.denylist.iter().map(|rule| &rule.class)
    }

    /// Checks explicit and daemon deny rules without recording an effect or
    /// opening a broker menu. Deferred human approvals use this before they
    /// journal their own nonblocking menu; ordinary allows still require a
    /// fresh human answer for a finite usage reset credit.
    pub fn denial_reason(&self, intent: &EffectIntent) -> Option<String> {
        match self.decision(intent) {
            PolicyDecision::Deny { reason } => Some(reason),
            PolicyDecision::Allow | PolicyDecision::Ask => None,
        }
    }

    fn remove_class(&mut self, class: &EffectClass) {
        self.allowlist.retain(|listed| listed != class);
        self.asklist.retain(|listed| listed != class);
        self.denylist.retain(|listed| &listed.class != class);
    }

    fn decision(&self, intent: &EffectIntent) -> PolicyDecision {
        if let Some(rule) = self
            .hard_denylist
            .iter()
            .find(|rule| class_rule_matches(&rule.class, &intent.class))
        {
            return PolicyDecision::Deny {
                reason: rule.reason.clone(),
            };
        }
        if let Some(rule) = self
            .denylist
            .iter()
            .find(|rule| class_rule_matches(&rule.class, &intent.class))
        {
            return PolicyDecision::Deny {
                reason: rule.reason.clone(),
            };
        }
        // A reset credit is a finite account resource. Session grants,
        // class-wide allow rules, and autonomous/auto-allow mode must never
        // spend one without a fresh human decision. An exact committed
        // one-shot answer can still authorize the bound intent through
        // `authorization_decision`.
        if intent.class == EffectClass::UsageResetApply {
            return PolicyDecision::Ask;
        }
        if self
            .always_allow
            .iter()
            .any(|rule| rule.class == intent.class && rule.args_digest == intent.args_digest)
            || self.session_allow.iter().any(|grant| grant.matches(intent))
            || self
                .allowlist
                .iter()
                .any(|listed| class_rule_matches(listed, &intent.class))
        {
            return PolicyDecision::Allow;
        }
        if self.auto_allow_asks {
            return PolicyDecision::Allow;
        }
        PolicyDecision::Ask
    }

    fn hard_denies(&self, intent: &EffectIntent) -> bool {
        self.hard_denylist
            .iter()
            .any(|rule| class_rule_matches(&rule.class, &intent.class))
    }
}

fn denied_effect_error(
    policy: &PermissionPolicy,
    intent: &EffectIntent,
    reason: String,
) -> ToolError {
    if policy.hard_denies(intent) {
        ToolError::RefusedByLockdown {
            tool: match &intent.class {
                EffectClass::FsRead => "fs_read",
                EffectClass::FsWrite => "fs_write",
                EffectClass::ProcessExec => "process_exec",
                EffectClass::RemoteExecution => "ssh_shell",
                EffectClass::Network { .. } => "network",
                EffectClass::ProviderTransport => "provider_transport",
                EffectClass::CheckpointRestore => "checkpoint_restore",
                EffectClass::GitOp => "git",
                EffectClass::AgentSpawn => "spawn_subagent",
                EffectClass::CredentialAccess => "credentials",
                EffectClass::GuiAct => "gui",
                EffectClass::ScreenObserve => "screen_observe",
                EffectClass::ScreenControl => "screen_control",
                EffectClass::MobileObserve => "mobile_observe",
                EffectClass::MobileControl => "mobile_control",
                EffectClass::ReadSms => "read_sms",
                EffectClass::PeerMessage => "peer_send",
                EffectClass::UsageResetApply => "usage_reset_apply",
            }
            .to_owned(),
            reason,
        }
    } else {
        ToolError::PermissionDenied { reason }
    }
}

/// Whether one policy-list class entry covers an intent's class. Classes
/// match exactly, with ONE deliberate widening (W-B): a `Network` rule with
/// an EMPTY host is the class-FAMILY rule — daemon defaults cannot know the
/// host a model will fetch before it asks, while menu-minted grants always
/// carry the real host and stay exact.
fn class_rule_matches(rule: &EffectClass, intent: &EffectClass) -> bool {
    if rule == intent {
        return true;
    }
    matches!(
        (rule, intent),
        (EffectClass::Network { host }, EffectClass::Network { .. }) if host.is_empty()
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleState {
    Intent,
    AuthorizedAllow,
    AuthorizedBlocked,
    Dispatched,
    Terminalizing,
    TerminalJournalFailed,
    Outcome,
}

#[derive(Debug, Clone)]
struct LifecycleRecord {
    intent: EffectIntent,
    state: LifecycleState,
}

#[derive(Debug, Clone)]
struct PendingPermission {
    menu: Menu,
    class: EffectClass,
    args_digest: String,
}

#[derive(Debug, Clone)]
struct OneShotRule {
    class: EffectClass,
    args_digest: String,
    decision: PolicyDecision,
}

/// A refusal read has one immutable journal position. Sending its result
/// changes visibility only. A retired page can never become current again.
pub struct RefusalPage {
    pub(crate) record: FileFreshness,
    read_seq: u64,
    stale: AtomicBool,
}

impl RefusalPage {
    pub(crate) fn can_count(&self, after: u64) -> bool {
        self.read_seq > after && !self.stale.load(Ordering::Acquire)
    }

    pub(crate) fn retire(&self) {
        self.stale.store(true, Ordering::Release);
    }
}

/// One set per session, branch and workspace selection. Only the dispatcher
/// that refused a call keeps its waiting page alive.
#[derive(Default)]
pub struct RefusalPages {
    files: Mutex<HashMap<PathBuf, Arc<Mutex<FilePages>>>>,
}

#[derive(Clone, Default)]
pub(crate) struct FilePages {
    pub(crate) newest_record: u64,
    pub(crate) waiting: Vec<Weak<RefusalPage>>,
    pub(crate) delivered: Option<Arc<RefusalPage>>,
}

impl FilePages {
    pub(crate) fn stage(
        file: &Mutex<Self>,
        record: FileFreshness,
        read_seq: u64,
    ) -> Arc<RefusalPage> {
        let page = Arc::new(RefusalPage {
            record,
            read_seq,
            stale: Default::default(),
        });
        let mut file = file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        file.waiting.retain(|p| p.strong_count() != 0);
        file.waiting.push(Arc::downgrade(&page));
        page
    }

    fn observe(&mut self, seq: u64) {
        self.newest_record = self.newest_record.max(seq);
        if let Some(page) = &self.delivered
            && !page.can_count(self.newest_record)
        {
            self.newest_record = self.newest_record.max(page.read_seq);
            page.retire();
            self.delivered = None;
        }
    }

    fn deliver(&mut self, page: Arc<RefusalPage>) {
        let pending = Arc::downgrade(&page);
        let Some(i) = self.waiting.iter().position(|p| p.ptr_eq(&pending)) else {
            return;
        };
        self.waiting.swap_remove(i);
        let after = self.delivered.as_ref().map_or(self.newest_record, |old| {
            old.read_seq.max(self.newest_record)
        });
        if page.can_count(after)
            && let Some(old) = self.delivered.replace(page)
        {
            old.retire();
        }
    }
}

impl RefusalPages {
    /// Reserve the file before reading. An intervening observation detaches
    /// this slot, so a read still in flight cannot join the replacement.
    pub(crate) fn file(&self, path: &Path) -> Arc<Mutex<FilePages>> {
        self.files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(path.to_owned())
            .or_default()
            .clone()
    }

    fn existing(&self, path: &Path) -> Option<Arc<Mutex<FilePages>>> {
        self.files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(path)
            .cloned()
    }

    pub(crate) fn snapshot(&self, path: &Path) -> Option<FilePages> {
        Some(
            self.existing(path)?
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
    }

    fn record(&self, path: &Path) {
        if let Some(file) = self
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(path)
        {
            file.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .observe(u64::MAX);
        }
    }

    pub fn reset(&self) {
        for (_, file) in self
            .files
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
        {
            file.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .observe(u64::MAX);
        }
    }

    pub fn replay(&self, path: &str, seq: u64) {
        if let Some(file) = self.existing(Path::new(path)) {
            file.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .observe(seq);
        }
    }

    pub fn has_delivered(&self, path: &Path) -> bool {
        self.snapshot(path).is_some_and(|file| {
            file.delivered
                .is_some_and(|p| p.can_count(file.newest_record))
        })
    }

    pub(crate) fn deliver(&self, page: Arc<RefusalPage>) {
        if let Some(file) = self.existing(Path::new(&page.record.path)) {
            file.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .deliver(page);
        }
    }
}

#[derive(Default)]
pub(crate) struct ReadDigests {
    pub(crate) durable: Option<String>,
    pub(crate) pages: Option<FilePages>,
}

struct BrokerJournalState {
    /// Terminal states are retained, never evicted. `Terminalizing` is an
    /// atomic ownership claim; dropping its authority before dispatch re-arms
    /// `Dispatched`.
    lifecycles: HashMap<EffectId, LifecycleRecord>,
    journaled_phases: Vec<EffectPhase>,
    terminal_errors: HashMap<EffectId, ToolError>,
    freshness: HashMap<PathBuf, String>,
    pages: Arc<RefusalPages>,
    dispatch_seq: u64,
}

impl BrokerJournalState {
    fn record_freshness(&mut self, record: FileFreshness) {
        let path = PathBuf::from(record.path);
        self.pages.record(&path);
        self.freshness.insert(path, record.digest);
    }

    fn record_phase(&mut self, phase: EffectPhase) {
        if let EffectPhase::Outcome {
            freshness: Some(record),
            ..
        } = &phase
        {
            self.record_freshness(record.clone());
        }
        self.journaled_phases.push(phase);
    }
}

/// Private intra-broker sharing lets a registered finalizer close a dispatched
/// effect after its caller is cancelled. No sink handle crosses the public
/// broker boundary.
struct BrokerJournal {
    sink: Arc<tokio::sync::Mutex<Box<dyn JournalSink>>>,
    state: Arc<Mutex<BrokerJournalState>>,
}

impl BrokerJournal {
    fn new(sink: Box<dyn JournalSink>) -> Self {
        Self {
            sink: Arc::new(tokio::sync::Mutex::new(sink)),
            state: Arc::new(Mutex::new(BrokerJournalState {
                lifecycles: HashMap::new(),
                journaled_phases: Vec::new(),
                terminal_errors: HashMap::new(),
                freshness: HashMap::new(),
                pages: Arc::default(),
                dispatch_seq: 0,
            })),
        }
    }

    fn journal_snapshot(&self) -> Vec<EffectPhase> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .journaled_phases
            .clone()
    }

    async fn require_checkpoint_support(&self, external_cas: bool) -> ToolResult<()> {
        let sink = self.sink.lock().await;
        if !sink.supports_checkpoint_batches() {
            return Err(ToolError::journal(
                "journal sink cannot atomically commit filesystem checkpoints",
            ));
        }
        if !external_cas && !sink.supports_checkpoint_artifacts() {
            return Err(ToolError::cas(
                "journal sink cannot durably freeze filesystem checkpoints",
            ));
        }
        Ok(())
    }

    async fn freeze_checkpoint(
        &self,
        input: FreezeCheckpointInput,
        capture: CheckpointCapture,
    ) -> ToolResult<CheckpointRecorded> {
        let mut sink = self.sink.lock().await;
        let mut cas = JournalCheckpointCas { sink: &mut **sink };
        freeze_checkpoint(&mut cas, input, capture).await
    }

    async fn append_phase(&self, phase: EffectPhase) -> ToolResult<()> {
        self.sink
            .lock()
            .await
            .append(EventPayload::Effect(phase.clone()))
            .await?;
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_phase(phase);
        Ok(())
    }

    async fn append_phases(&self, phases: Vec<EffectPhase>) -> ToolResult<()> {
        let payloads = phases.iter().cloned().map(EventPayload::Effect).collect();
        let mut sink = self.sink.lock().await;
        sink.append_batch(payloads).await?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.dispatch_seq = sink.dispatch_sequence();
        state.journaled_phases.extend(phases);
        Ok(())
    }

    async fn append_phase_with_checkpoint(
        &self,
        phase: EffectPhase,
        checkpoint: CheckpointRecorded,
    ) -> ToolResult<()> {
        self.sink
            .lock()
            .await
            .append_checkpointed(
                EventPayload::Effect(phase.clone()),
                EventPayload::CheckpointRecorded(checkpoint),
            )
            .await?;
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_phase(phase);
        Ok(())
    }

    fn restore_freshness(&self, freshness: impl IntoIterator<Item = FileFreshness>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for record in freshness {
            state.record_freshness(record);
        }
    }

    fn insert_intent(&self, intent: EffectIntent, state: LifecycleState) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lifecycles
            .insert(intent.effect.clone(), LifecycleRecord { intent, state });
    }

    fn require_state(&self, effect: &EffectId, expected: LifecycleState) -> ToolResult<()> {
        let actual = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lifecycles
            .get(effect)
            .map(|record| record.state);
        if actual == Some(expected) {
            return Ok(());
        }
        Err(ToolError::Lifecycle {
            message: format!("effect {effect} is {actual:?}, expected {expected:?}"),
        })
    }

    fn require_recorded_intent(&self, intent: &EffectIntent) -> ToolResult<EffectIntent> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = state.lifecycles.get(&intent.effect) else {
            return Err(ToolError::Lifecycle {
                message: format!("effect {} has no journaled intent", intent.effect),
            });
        };
        if record.intent != *intent {
            return Err(ToolError::Lifecycle {
                message: format!(
                    "effect {} does not match its journaled intent (expected digest {}, received {})",
                    intent.effect, record.intent.args_digest, intent.args_digest
                ),
            });
        }
        Ok(record.intent.clone())
    }

    fn set_state(&self, effect: &EffectId, state: LifecycleState) -> ToolResult<()> {
        let mut journal = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let record = journal
            .lifecycles
            .get_mut(effect)
            .ok_or_else(|| ToolError::Lifecycle {
                message: format!("effect {effect} has no journaled intent"),
            })?;
        record.state = state;
        Ok(())
    }

    /// Atomically transfers terminalization ownership exactly once.
    ///
    /// `Terminalizing`, `TerminalJournalFailed`, and `Outcome` are successful
    /// no-op states for competing writers. Earlier lifecycle states remain
    /// errors because they have not crossed the durable dispatch boundary.
    fn claim_terminal(&self, intent: &EffectIntent) -> ToolResult<Option<TerminalClaim>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = state.lifecycles.get_mut(&intent.effect) else {
            return Err(ToolError::Lifecycle {
                message: format!("effect {} has no journaled intent", intent.effect),
            });
        };
        if record.intent != *intent {
            return Err(ToolError::Lifecycle {
                message: format!(
                    "effect {} does not match its journaled intent (expected digest {}, received {})",
                    intent.effect, record.intent.args_digest, intent.args_digest
                ),
            });
        }
        match record.state {
            LifecycleState::Dispatched => {
                record.state = LifecycleState::Terminalizing;
                Ok(Some(TerminalClaim {
                    journal: self.clone(),
                    effect: intent.effect.clone(),
                    dispatched: false,
                    settled: false,
                }))
            }
            LifecycleState::Terminalizing
            | LifecycleState::TerminalJournalFailed
            | LifecycleState::Outcome => Ok(None),
            state => Err(ToolError::Lifecycle {
                message: format!(
                    "effect {} is {state:?}, expected {:?}",
                    intent.effect,
                    LifecycleState::Dispatched
                ),
            }),
        }
    }

    fn close_sweep_candidates(&self) -> Vec<EffectIntent> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut candidates = state
            .lifecycles
            .values_mut()
            .filter_map(|record| {
                if record.state == LifecycleState::Terminalizing {
                    record.state = LifecycleState::Dispatched;
                }
                (record.state == LifecycleState::Dispatched).then(|| record.intent.clone())
            })
            .collect::<Vec<_>>();
        candidates.sort_by(|left, right| left.effect.as_str().cmp(right.effect.as_str()));
        candidates
    }

    fn mark_outcome(&self, effect: &EffectId) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(record) = state.lifecycles.get_mut(effect) {
            debug_assert_eq!(record.state, LifecycleState::Terminalizing);
            record.state = LifecycleState::Outcome;
        } else {
            debug_assert!(false, "terminal claim retains its lifecycle record");
        }
    }

    fn mark_terminal_journal_failed(&self, effect: &EffectId, error: ToolError) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(record) = state.lifecycles.get_mut(effect) {
            debug_assert_eq!(record.state, LifecycleState::Terminalizing);
            record.state = LifecycleState::TerminalJournalFailed;
            state.terminal_errors.insert(effect.clone(), error);
        } else {
            debug_assert!(false, "terminal claim retains its lifecycle record");
        }
    }

    fn abandon_terminal(&self, effect: &EffectId) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(record) = state.lifecycles.get_mut(effect)
            && record.state == LifecycleState::Terminalizing
        {
            record.state = LifecycleState::Dispatched;
        }
    }

    fn take_terminal_errors(&self) -> Vec<(EffectId, ToolError)> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut errors = state.terminal_errors.drain().collect::<Vec<_>>();
        errors.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
        errors
    }

    /// Completes an effect from inside a task already owned by the broker's
    /// finalizer set.
    async fn finish_in_finalizer<T>(
        &self,
        intent: &EffectIntent,
        result: ToolResult<T>,
        freshness: Option<FileFreshness>,
        workspace_mutation: Option<WorkspaceMutation>,
    ) -> ToolResult<T> {
        let outcome = match &result {
            Ok(_) => EffectOutcome::Ok,
            Err(error) => EffectOutcome::Failed {
                error: error.to_string(),
            },
        };
        let Some(claim) = self.claim_terminal(intent)? else {
            return result;
        };
        match claim
            .append(outcome, freshness, workspace_mutation, None)
            .await
        {
            Ok(()) => result,
            Err(error) => Err(error),
        }
    }
}

struct JournalCheckpointCas<'a> {
    sink: &'a mut dyn JournalSink,
}

#[async_trait]
impl CasSink for JournalCheckpointCas<'_> {
    async fn put(&mut self, bytes: &[u8]) -> ToolResult<ArtifactRef> {
        self.sink.put_checkpoint_artifact(bytes).await
    }

    async fn put_file(&mut self, path: &Path) -> ToolResult<ArtifactRef> {
        let bytes = fs::read(path)
            .map_err(|error| ToolError::io("read journal checkpoint artifact", path, error))?;
        self.put(&bytes).await
    }
}

impl Clone for BrokerJournal {
    fn clone(&self) -> Self {
        Self {
            sink: Arc::clone(&self.sink),
            state: Arc::clone(&self.state),
        }
    }
}

/// Unique, non-cloneable authority to append one terminal phase.
struct TerminalClaim {
    journal: BrokerJournal,
    effect: EffectId,
    dispatched: bool,
    settled: bool,
}

impl TerminalClaim {
    /// Appends and settles inside a broker-owned finalizer task.
    ///
    /// Before the first poll, dropping this future is a pre-dispatch
    /// cancellation and re-arms the claim. Once polled, the sink append,
    /// lifecycle transition, and settlement remain one owned task unit.
    async fn append(
        mut self,
        outcome: EffectOutcome,
        freshness: Option<FileFreshness>,
        workspace_mutation: Option<WorkspaceMutation>,
        checkpoint: Option<CheckpointRecorded>,
    ) -> ToolResult<()> {
        self.dispatched = true;
        let phase = EffectPhase::Outcome {
            effect: self.effect.clone(),
            outcome,
            freshness,
            workspace_mutation,
        };
        let appended = match checkpoint {
            Some(checkpoint) => {
                self.journal
                    .append_phase_with_checkpoint(phase, checkpoint)
                    .await
            }
            None => self.journal.append_phase(phase).await,
        };
        match appended {
            Ok(()) => {
                self.journal.mark_outcome(&self.effect);
                self.settled = true;
                Ok(())
            }
            Err(error) => {
                self.journal
                    .mark_terminal_journal_failed(&self.effect, error.clone());
                self.settled = true;
                Err(error)
            }
        }
    }
}

impl Drop for TerminalClaim {
    fn drop(&mut self) {
        if !self.dispatched && !self.settled {
            self.journal.abandon_terminal(&self.effect);
        }
    }
}

pub(crate) struct EffectFinish {
    journal: BrokerJournal,
    intent: EffectIntent,
}

pub(crate) struct FinalizerObserver {
    id: u64,
    observed: Arc<Mutex<HashSet<u64>>>,
}

impl FinalizerObserver {
    pub(crate) fn observe(self) {
        self.observed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(self.id);
    }
}

impl EffectFinish {
    pub(crate) async fn freeze_checkpoint(
        &self,
        input: FreezeCheckpointInput,
        capture: CheckpointCapture,
    ) -> ToolResult<CheckpointRecorded> {
        self.journal.freeze_checkpoint(input, capture).await
    }

    #[allow(dead_code)]
    pub(crate) async fn finish<T>(self, result: ToolResult<T>) -> ToolResult<T> {
        self.journal
            .finish_in_finalizer(&self.intent, result, None, None)
            .await
    }

    #[allow(dead_code)]
    pub(crate) async fn finish_with_freshness<T>(
        self,
        result: ToolResult<T>,
        freshness: Option<FileFreshness>,
    ) -> ToolResult<T> {
        self.journal
            .finish_in_finalizer(&self.intent, result, freshness, None)
            .await
    }

    pub(crate) async fn finish_with_checkpoint<T>(
        self,
        result: ToolResult<T>,
        freshness: Option<FileFreshness>,
        workspace_mutation: Option<WorkspaceMutation>,
        checkpoint: Option<CheckpointRecorded>,
    ) -> ToolResult<T> {
        let outcome = match &result {
            Ok(_) => EffectOutcome::Ok,
            Err(error) => EffectOutcome::Failed {
                error: error.to_string(),
            },
        };
        let Some(claim) = self.journal.claim_terminal(&self.intent)? else {
            return result;
        };
        match claim
            .append(outcome, freshness, workspace_mutation, checkpoint)
            .await
        {
            Ok(()) => result,
            Err(error) => Err(error),
        }
    }

    #[allow(dead_code)]
    pub(crate) async fn finish_outcome(self, outcome: EffectOutcome) -> ToolResult<()> {
        let Some(claim) = self.journal.claim_terminal(&self.intent)? else {
            return Ok(());
        };
        claim.append(outcome, None, None, None).await
    }

    pub(crate) async fn finish_outcome_with_workspace_mutation(
        self,
        outcome: EffectOutcome,
        workspace_mutation: Option<WorkspaceMutation>,
    ) -> ToolResult<()> {
        let Some(claim) = self.journal.claim_terminal(&self.intent)? else {
            return Ok(());
        };
        claim.append(outcome, None, workspace_mutation, None).await
    }
}

/// Normalizes, authorizes, and journals effectful operations.
pub struct EffectBroker {
    journal: BrokerJournal,
    workspace_root: PathBuf,
    workspace_dir: Option<haider_platform::WorkspaceDirectory>,
    session_id: SessionId,
    freshness_scope: String,
    worker_generation: u64,
    started_at_ms: u64,
    next_effect: u64,
    next_menu: u64,
    pending_permissions: HashMap<MenuId, PendingPermission>,
    approval_previews: HashMap<EffectId, Vec<String>>,
    file_review_recipes: HashMap<EffectId, FileReviewRecipe>,
    one_shot_rules: Vec<OneShotRule>,
    next_finalizer: u64,
    finalizers: tokio::task::JoinSet<(u64, Option<ToolError>)>,
    observed_finalizers: Arc<Mutex<HashSet<u64>>>,
    computer_cancellations: HashMap<EffectId, ComputerCancelToken>,
    mobile_cancellations: HashMap<EffectId, MobileCancelToken>,
    workspace_receipts: WorkspaceReceiptTracker,
    pub(crate) processes: ProcessRegistry,
}

impl EffectBroker {
    /// Creates a broker rooted at `workspace_root`.
    ///
    /// Construction consumes `journal`; production adapters must themselves
    /// be constructed by consuming the sole underlying store handle by value.
    ///
    /// `worker_generation` is the durable actor generation. Together with the
    /// session, broker start time, and local counters it prevents identity
    /// reuse across same-millisecond restarts.
    pub fn new(
        journal: Box<dyn JournalSink>,
        workspace_root: impl AsRef<Path>,
        session_id: SessionId,
        worker_generation: u64,
    ) -> ToolResult<Self> {
        Self::new_at(
            journal,
            workspace_root,
            session_id,
            worker_generation,
            unix_time_ms(),
        )
    }

    /// Deterministic constructor for restart tests and actor integration.
    ///
    /// As with [`Self::new`], `journal` must own the sole underlying store
    /// handle and is consumed by this constructor.
    pub fn new_at(
        journal: Box<dyn JournalSink>,
        workspace_root: impl AsRef<Path>,
        session_id: SessionId,
        worker_generation: u64,
        started_at_ms: u64,
    ) -> ToolResult<Self> {
        let requested_root = workspace_root.as_ref();
        let workspace_root = fs::canonicalize(requested_root)
            .map_err(|error| ToolError::io("canonicalize workspace root", requested_root, error))?;
        Self::new_canonical_at(
            journal,
            workspace_root,
            session_id,
            worker_generation,
            started_at_ms,
        )
    }

    /// Creates a broker from a canonical root already validated by session
    /// authority. Unlike [`Self::new`], this does not perform a second full
    /// canonicalization walk on the turn-start hot path. The final component
    /// is still opened as a no-follow directory before any receipt exists.
    pub fn new_canonical(
        journal: Box<dyn JournalSink>,
        workspace_root: impl AsRef<Path>,
        session_id: SessionId,
        worker_generation: u64,
    ) -> ToolResult<Self> {
        Self::new_canonical_at(
            journal,
            workspace_root.as_ref().to_path_buf(),
            session_id,
            worker_generation,
            unix_time_ms(),
        )
    }

    /// Creates a broker for a validated dated allocation whose exact leaf is
    /// intentionally absent. Non-workspace effects can still be journaled;
    /// callers must install the anchored leaf with
    /// [`Self::materialize_workspace`] before dispatching a workspace effect.
    pub fn new_pending(
        journal: Box<dyn JournalSink>,
        workspace_root: std::path::PathBuf,
        session_id: SessionId,
        worker_generation: u64,
    ) -> ToolResult<Self> {
        if !workspace_root.is_absolute() {
            return Err(ToolError::invalid_argument(
                "pending workspace root must be absolute",
            ));
        }
        Ok(Self {
            journal: BrokerJournal::new(journal),
            workspace_root,
            workspace_dir: None,
            freshness_scope: session_id.as_str().to_owned(),
            session_id,
            worker_generation,
            started_at_ms: unix_time_ms(),
            next_effect: 0,
            next_menu: 0,
            pending_permissions: HashMap::new(),
            approval_previews: HashMap::new(),
            file_review_recipes: HashMap::new(),
            one_shot_rules: Vec::new(),
            next_finalizer: 0,
            finalizers: tokio::task::JoinSet::new(),
            observed_finalizers: Arc::new(Mutex::new(HashSet::new())),
            computer_cancellations: HashMap::new(),
            mobile_cancellations: HashMap::new(),
            workspace_receipts: WorkspaceReceiptTracker::default(),
            processes: ProcessRegistry::default(),
        })
    }

    fn new_canonical_at(
        journal: Box<dyn JournalSink>,
        workspace_root: PathBuf,
        session_id: SessionId,
        worker_generation: u64,
        started_at_ms: u64,
    ) -> ToolResult<Self> {
        if !workspace_root.is_dir() {
            return Err(ToolError::invalid_argument(format!(
                "workspace root is not a directory: {}",
                workspace_root.display()
            )));
        }
        let workspace_dir = haider_platform::open_workspace_directory(&workspace_root)
            .map_err(|error| ToolError::io("open workspace root", &workspace_root, error))?;
        Self::new_anchored_at(
            journal,
            workspace_root,
            workspace_dir,
            session_id,
            worker_generation,
            started_at_ms,
        )
    }

    /// Embedding ceiling: consumes the caller's already anchored workspace.
    pub fn new_anchored(
        journal: Box<dyn JournalSink>,
        workspace_root: std::path::PathBuf,
        workspace_dir: haider_platform::WorkspaceDirectory,
        session_id: SessionId,
        worker_generation: u64,
    ) -> ToolResult<Self> {
        Self::new_anchored_at(
            journal,
            workspace_root,
            workspace_dir,
            session_id,
            worker_generation,
            unix_time_ms(),
        )
    }

    fn new_anchored_at(
        journal: Box<dyn JournalSink>,
        workspace_root: std::path::PathBuf,
        workspace_dir: haider_platform::WorkspaceDirectory,
        session_id: SessionId,
        worker_generation: u64,
        started_at_ms: u64,
    ) -> ToolResult<Self> {
        Ok(Self {
            journal: BrokerJournal::new(journal),
            workspace_root,
            workspace_dir: Some(workspace_dir),
            freshness_scope: session_id.as_str().to_owned(),
            session_id,
            worker_generation,
            started_at_ms,
            next_effect: 0,
            next_menu: 0,
            pending_permissions: HashMap::new(),
            approval_previews: HashMap::new(),
            file_review_recipes: HashMap::new(),
            one_shot_rules: Vec::new(),
            next_finalizer: 0,
            finalizers: tokio::task::JoinSet::new(),
            observed_finalizers: Arc::new(Mutex::new(HashSet::new())),
            computer_cancellations: HashMap::new(),
            mobile_cancellations: HashMap::new(),
            workspace_receipts: WorkspaceReceiptTracker::default(),
            processes: ProcessRegistry::default(),
        })
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Installs the exact no-follow directory handle created for a pending
    /// allocation. A second installation is refused so authority cannot be
    /// silently rebound within one broker.
    pub fn materialize_workspace(
        &mut self,
        workspace_dir: haider_platform::WorkspaceDirectory,
    ) -> ToolResult<()> {
        if self.workspace_dir.is_some() {
            return Err(ToolError::invalid_argument(
                "workspace is already materialized",
            ));
        }
        self.workspace_dir = Some(workspace_dir);
        Ok(())
    }

    #[must_use]
    pub fn workspace_is_materialized(&self) -> bool {
        self.workspace_dir.is_some()
    }

    pub(crate) fn duplicate_workspace_dir(
        &self,
    ) -> ToolResult<haider_platform::WorkspaceDirectory> {
        let directory = self.workspace_dir.as_ref().ok_or_else(|| {
            ToolError::invalid_argument(format!(
                "workspace root is not materialized: {}",
                self.workspace_root.display()
            ))
        })?;
        haider_platform::duplicate_workspace_directory(directory)
            .map_err(|error| ToolError::io("duplicate workspace root", &self.workspace_root, error))
    }

    pub(crate) fn workspace_receipt_future(
        &self,
    ) -> impl Future<Output = WorkspaceReceiptLease> + Send + 'static {
        let tracker = self.workspace_receipts.clone();
        let root = self.workspace_root.clone();
        async move { tracker.begin_foreground_for_root(root).await }
    }

    pub(crate) async fn begin_detached_workspace_receipt(&self) -> WorkspaceReceiptLease {
        self.workspace_receipts
            .begin_detached_for_root(self.workspace_root.clone())
            .await
    }

    pub(crate) fn invalidate_workspace_receipts(&self) {
        self.workspace_receipts.invalidate();
    }

    /// Test seam, compiled only into unit tests and `test-support` builds
    /// (dev-dependencies): receipt-sensitive tests assert mutation detection,
    /// not the production 500 ms receipt budget, so they run with the long but
    /// bounded `TEST_RECEIPT_WALL_TIME` instead.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_workspace_receipt_wall_time_for_tests(&mut self, wall_time: std::time::Duration) {
        assert!(
            self.workspace_receipts.needs_initial_receipt(),
            "set the receipt budget before the first workspace receipt"
        );
        self.workspace_receipts.set_wall_time_for_tests(wall_time);
    }

    #[cfg(all(test, unix))]
    pub(crate) fn workspace_receipt_wall_time(&self) -> std::time::Duration {
        self.workspace_receipts.wall_time()
    }

    /// Read-only copy of every effect phase whose durable append succeeded.
    ///
    /// The sink itself is intentionally neither borrowed nor recoverable.
    pub fn journal_snapshot(&self) -> Vec<EffectPhase> {
        self.journal.journal_snapshot()
    }

    /// Restores session-scoped freshness reduced from this session's durable
    /// terminal effect outcomes. Paths are workspace-relative and are checked
    /// before entering the broker-owned map.
    pub fn restore_freshness(
        &mut self,
        freshness: impl IntoIterator<Item = FileFreshness>,
    ) -> ToolResult<()> {
        let mut checked = Vec::new();
        for record in freshness {
            let relative = PathBuf::from(&record.path);
            if relative.as_os_str().is_empty()
                || relative.is_absolute()
                || relative.components().any(|component| {
                    !matches!(
                        component,
                        std::path::Component::Normal(_) | std::path::Component::CurDir
                    )
                })
            {
                return Err(ToolError::WorkspaceBoundary {
                    workspace_root: self.workspace_root.clone(),
                    requested_path: relative,
                    resolved_path: None,
                });
            }
            checked.push(record);
        }
        self.journal.restore_freshness(checked);
        Ok(())
    }

    pub fn set_refusal_pages(&mut self, pages: Arc<RefusalPages>) {
        self.journal
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pages = pages;
    }

    pub(crate) fn refusal_file(&self, path: &Path) -> Arc<Mutex<FilePages>> {
        self.journal
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pages
            .file(path)
    }

    pub(crate) fn dispatch_sequence(&self) -> u64 {
        self.journal
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .dispatch_seq
    }

    pub fn note_delivered_read(&mut self, page: Arc<RefusalPage>) {
        self.journal
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pages
            .deliver(page);
    }

    pub(crate) fn read_digests(&self, relative_path: &Path) -> ReadDigests {
        let state = self
            .journal
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ReadDigests {
            durable: state.freshness.get(relative_path).cloned(),
            pages: state.pages.snapshot(relative_path),
        }
    }

    pub fn set_freshness_profile_scope(&mut self, profile_scope: impl Into<String>) {
        self.freshness_scope = profile_scope.into();
    }

    pub(crate) fn freshness_profile_scope(&self) -> &str {
        &self.freshness_scope
    }

    /// Drains finalizers, then reconciles unterminated dispatches to `Unknown`.
    ///
    /// Operation errors already returned by filesystem mutations are considered
    /// observed. Errors from a cancelled caller, task failure, or terminal
    /// append are returned here, with terminal append errors keyed by effect
    /// and the complete reconciliation report retained on
    /// [`EffectBrokerCloseError`]. A successful report names every effect
    /// reconciled by the close sweep.
    /// Process death is instead recovered by the W3 dispatched-without-terminal
    /// startup reconciliation seam.
    pub async fn close(self) -> Result<EffectBrokerCloseReport, EffectBrokerCloseError> {
        self.close_with_fallback(false).await
    }

    /// Drains work abandoned by an orderly caller cancellation.
    ///
    /// Authoritative process/computer finalizers still win. Only a residual
    /// dispatch with no terminal fact is closed as `Cancelled`; ordinary
    /// [`Self::close`] and startup recovery retain `Unknown` for crash windows.
    pub async fn cancel(self) -> Result<EffectBrokerCloseReport, EffectBrokerCloseError> {
        self.close_with_fallback(true).await
    }

    async fn close_with_fallback(
        mut self,
        cancelled: bool,
    ) -> Result<EffectBrokerCloseReport, EffectBrokerCloseError> {
        // Detached tasks retain a receipt lease after leaving the broker. Turn
        // close makes their remaining lifetime attribution-ambiguous without
        // cancelling the process itself.
        self.workspace_receipts.invalidate();
        self.processes.cancel_all();
        let mut errors = Vec::new();
        self.drain_finalizers(&mut errors).await;

        let mut reconciled_effects = Vec::new();
        for intent in self.journal.close_sweep_candidates() {
            let claim = match self.journal.claim_terminal(&intent) {
                Ok(claim) => claim,
                Err(error) => {
                    errors.push(error);
                    continue;
                }
            };
            let Some(claim) = claim else {
                continue;
            };
            let outcome = if cancelled
                || self
                    .computer_cancellations
                    .get(&intent.effect)
                    .is_some_and(ComputerCancelToken::is_cancelled)
                || self
                    .mobile_cancellations
                    .get(&intent.effect)
                    .is_some_and(MobileCancelToken::is_cancelled)
            {
                EffectOutcome::Cancelled
            } else {
                EffectOutcome::Unknown
            };
            let (id, result) = self.register_terminal_append(claim, outcome, None, None);
            match result.await {
                Ok(Ok(())) => {
                    self.observe_finalizer(id);
                    reconciled_effects.push(intent.effect);
                }
                Ok(Err(_)) => {
                    self.observe_finalizer(id);
                }
                Err(_) => {
                    // The JoinSet retains the task failure with its full
                    // diagnostic; the second drain records it below.
                }
            }
        }
        self.drain_finalizers(&mut errors).await;

        let terminal_errors = self.journal.take_terminal_errors();
        errors.retain(|error| {
            !terminal_errors
                .iter()
                .any(|(_, terminal_error)| terminal_error == error)
        });
        let leaked_processes = self.processes.leaked_call_ids();
        errors.extend(leaked_processes.iter().map(|call_id| ToolError::Runtime {
            message: format!(
                "process `{call_id}` leaked after process-group termination escalation"
            ),
        }));
        finish_close(
            EffectBrokerCloseReport {
                reconciled_effects,
                leaked_processes,
            },
            errors,
            terminal_errors,
        )
    }

    /// Produces and journals an intent whose digest is the BLAKE3 hash of
    /// recursively key-sorted JSON arguments.
    pub async fn normalize<O>(&mut self, operation: &O) -> ToolResult<EffectIntent>
    where
        O: EffectOperation,
    {
        let (intent, approval_preview, file_review_recipe) = self.prepare_intent(operation)?;
        self.append_phase(EffectPhase::Intent(intent.clone()))
            .await?;
        self.record_intent(
            &intent,
            LifecycleState::Intent,
            &approval_preview,
            file_review_recipe.as_ref(),
        );
        Ok(intent)
    }

    fn prepare_intent<O>(
        &mut self,
        operation: &O,
    ) -> ToolResult<(EffectIntent, Vec<String>, Option<FileReviewRecipe>)>
    where
        O: EffectOperation,
    {
        let canonical = canonical_json(operation.canonical_arguments(&self.workspace_root)?)?;
        let args_digest = format!("blake3:{}", blake3::hash(&canonical).to_hex());
        self.next_effect += 1;
        let intent = EffectIntent {
            effect: EffectId::new(format!(
                "effect-{}-{}-{}-{}",
                self.session_id.as_str(),
                self.worker_generation,
                self.started_at_ms,
                self.next_effect
            )),
            class: operation.effect_class(),
            summary: operation.summary(),
            args_digest,
            workspace_revision: operation.workspace_revision(),
        };
        Ok((
            intent,
            operation.approval_preview(),
            operation.file_review_recipe(),
        ))
    }

    fn record_intent(
        &mut self,
        intent: &EffectIntent,
        state: LifecycleState,
        approval_preview: &[String],
        file_review_recipe: Option<&FileReviewRecipe>,
    ) {
        self.journal.insert_intent(intent.clone(), state);
        self.approval_previews
            .insert(intent.effect.clone(), approval_preview.to_vec());
        if let Some(recipe) = file_review_recipe {
            self.file_review_recipes
                .insert(intent.effect.clone(), recipe.clone());
        }
    }

    /// Evaluates and journals the authorization verdict for one intent.
    pub async fn authorize(
        &mut self,
        intent: &EffectIntent,
        policy: &PermissionPolicy,
    ) -> ToolResult<AuthorizationVerdict> {
        self.require_state(&intent.effect, LifecycleState::Intent)?;
        let recorded = self.require_recorded_intent(intent)?;
        let decision = self.authorization_decision(&recorded, policy);
        let (verdict, pending_permission) =
            self.authorization_verdict(&recorded, decision, None, None)?;
        self.append_phase(EffectPhase::Authorized {
            effect: intent.effect.clone(),
            verdict: verdict.clone(),
        })
        .await?;
        self.record_authorization(intent, &verdict, pending_permission)?;
        Ok(verdict)
    }

    fn authorization_decision(
        &mut self,
        recorded: &EffectIntent,
        policy: &PermissionPolicy,
    ) -> PolicyDecision {
        let policy_decision = policy.decision(recorded);
        match policy_decision {
            // Current hard/explicit policy denies are the highest authority.
            PolicyDecision::Deny { .. } => policy_decision,
            // A previously committed answer is explicit user intent for this
            // exact class+argument digest. It must beat both ordinary policy
            // allows and Autonomous's residual-Ask promotion.
            PolicyDecision::Allow | PolicyDecision::Ask => self
                .take_one_shot_decision(recorded)
                .unwrap_or(policy_decision),
        }
    }

    fn authorization_verdict(
        &mut self,
        recorded: &EffectIntent,
        decision: PolicyDecision,
        prepared_preview: Option<&[String]>,
        prepared_file_review: Option<&FileReviewRecipe>,
    ) -> ToolResult<(AuthorizationVerdict, Option<(MenuId, PendingPermission)>)> {
        let mut pending_permission = None;
        let verdict = match decision {
            PolicyDecision::Allow => AuthorizationVerdict::Allow,
            PolicyDecision::Ask => {
                let menu =
                    self.permission_menu_for(recorded, prepared_preview, prepared_file_review)?;
                let menu_id = menu.id.clone();
                pending_permission = Some((
                    menu_id.clone(),
                    PendingPermission {
                        menu,
                        class: recorded.class.clone(),
                        args_digest: recorded.args_digest.clone(),
                    },
                ));
                AuthorizationVerdict::Ask { menu: menu_id }
            }
            PolicyDecision::Deny { reason } => AuthorizationVerdict::Deny { reason },
        };
        Ok((verdict, pending_permission))
    }

    fn record_authorization(
        &mut self,
        intent: &EffectIntent,
        verdict: &AuthorizationVerdict,
        pending_permission: Option<(MenuId, PendingPermission)>,
    ) -> ToolResult<()> {
        let state = if matches!(
            verdict,
            AuthorizationVerdict::Allow | AuthorizationVerdict::PreAuthorized { .. }
        ) {
            LifecycleState::AuthorizedAllow
        } else {
            LifecycleState::AuthorizedBlocked
        };
        self.set_state(&intent.effect, state)?;
        self.file_review_recipes.remove(&intent.effect);
        // Register the menu only after its `Ask` verdict is durably journaled
        // and the broker's lifecycle reflects that durable authorization.
        if let Some((menu_id, pending)) = pending_permission {
            self.pending_permissions.insert(menu_id, pending);
        }
        Ok(())
    }

    /// Converts a journaled deny verdict through the same hard-ceiling
    /// classifier used by the broker's one-shot helpers. Dispatchers with a
    /// custom authorize/dispatch sequence must not erase a lockdown denial
    /// into an ordinary user-policy refusal.
    pub fn denial_error(
        &self,
        policy: &PermissionPolicy,
        intent: &EffectIntent,
        reason: String,
    ) -> ToolError {
        denied_effect_error(policy, intent, reason)
    }

    pub fn permission_menu(&self, menu: &MenuId) -> Option<&Menu> {
        self.pending_permissions
            .get(menu)
            .map(|permission| &permission.menu)
    }

    /// Resolves a permission menu into a one-shot or persistent policy rule.
    ///
    /// The operation is retried as a fresh effect after resolution. This keeps
    /// every effect's journal at exactly one `Authorized` phase.
    pub fn resolve_permission(
        &mut self,
        answer: &MenuAnswer,
        policy: &mut PermissionPolicy,
    ) -> ToolResult<()> {
        let pending = self
            .pending_permissions
            .get(&answer.menu)
            .cloned()
            .ok_or_else(|| ToolError::InvalidArgument {
                message: format!("unknown permission menu {}", answer.menu),
            })?;
        let decision = selected_decision(&pending.menu, answer)?;
        self.pending_permissions.remove(&answer.menu);
        self.apply_permission_decision(pending.class, pending.args_digest, decision, policy)?;
        Ok(())
    }

    /// Restores a permission decision from the exact durable menu that the
    /// daemon's first-committed-wins CAS resolved. This is used when a daemon
    /// restarts while approval is pending; callers must supply the committed
    /// menu and answer read from the journal, never raw client input.
    pub fn restore_permission(
        &mut self,
        menu: &Menu,
        answer: &MenuAnswer,
        class: EffectClass,
        args_digest: String,
        policy: &mut PermissionPolicy,
    ) -> ToolResult<()> {
        if answer.menu != menu.id {
            return Err(ToolError::InvalidMenuAnswer {
                menu: answer.menu.clone(),
                message: format!(
                    "answer targets {}, but durable permission menu is {}",
                    answer.menu, menu.id
                ),
            });
        }
        if !matches!(&menu.kind, MenuKind::Permission { .. }) {
            return Err(ToolError::InvalidArgument {
                message: format!("menu {} is not a permission menu", menu.id),
            });
        }
        let decision = selected_decision(menu, answer)?;
        self.apply_permission_decision(class, args_digest, decision, policy)?;
        Ok(())
    }

    fn apply_permission_decision(
        &mut self,
        class: EffectClass,
        args_digest: String,
        decision: DecisionKind,
        policy: &mut PermissionPolicy,
    ) -> ToolResult<()> {
        match decision {
            DecisionKind::AllowOnce => self.one_shot_rules.push(OneShotRule {
                class,
                args_digest,
                decision: PolicyDecision::Allow,
            }),
            DecisionKind::AllowAlways => {
                policy.allow_session_grant(SessionGrant::for_effect(class, args_digest))?
            }
            DecisionKind::RejectOnce => self.one_shot_rules.push(OneShotRule {
                class,
                args_digest,
                decision: PolicyDecision::Deny {
                    reason: "rejected once by user".into(),
                },
            }),
            DecisionKind::RejectAlways => {
                policy.deny(class, "rejected always by user");
            }
        }
        Ok(())
    }

    pub async fn journal_dispatched(&mut self, intent: &EffectIntent) -> ToolResult<()> {
        self.require_recorded_intent(intent)?;
        self.require_state(&intent.effect, LifecycleState::AuthorizedAllow)?;
        self.append_phase(EffectPhase::Dispatched {
            effect: intent.effect.clone(),
        })
        .await?;
        self.set_state(&intent.effect, LifecycleState::Dispatched)?;
        Ok(())
    }

    /// Journals a user-initiated authorization and dispatches without applying
    /// model-effect permission policy. This is reserved for direct composer
    /// actions such as `!cmd`.
    pub(crate) async fn begin_user_typed<O>(&mut self, operation: &O) -> ToolResult<EffectIntent>
    where
        O: EffectOperation,
    {
        let intent = self.normalize(operation).await?;
        self.append_phase(EffectPhase::Authorized {
            effect: intent.effect.clone(),
            verdict: AuthorizationVerdict::PreAuthorized {
                source: AuthorizationSource::UserTyped,
            },
        })
        .await?;
        self.set_state(&intent.effect, LifecycleState::AuthorizedAllow)?;
        self.journal_dispatched(&intent).await?;
        Ok(intent)
    }

    pub async fn journal_outcome(
        &mut self,
        intent: &EffectIntent,
        outcome: EffectOutcome,
    ) -> ToolResult<()> {
        self.dispatch_terminal(intent, outcome, None, None).await
    }

    /// Terminalizes a computer effect after relinquishing cancellation
    /// ownership. Removing before the first terminal append poll is
    /// intentional: once the backend returned, a dropped/failed outcome
    /// journal is an honest `Unknown`, not a fabricated action cancellation.
    pub async fn journal_computer_outcome(
        &mut self,
        intent: &EffectIntent,
        outcome: EffectOutcome,
    ) -> ToolResult<()> {
        self.computer_cancellations.remove(&intent.effect);
        self.dispatch_terminal(intent, outcome, None, None).await
    }

    /// Terminalizes a mobile effect after relinquishing cancellation
    /// ownership, preserving an honest `Unknown` if outcome journaling is
    /// interrupted after the backend returned.
    pub async fn journal_mobile_outcome(
        &mut self,
        intent: &EffectIntent,
        outcome: EffectOutcome,
    ) -> ToolResult<()> {
        self.mobile_cancellations.remove(&intent.effect);
        self.dispatch_terminal(intent, outcome, None, None).await
    }

    /// Reconciles a dispatch/outcome recovery window explicitly.
    ///
    /// `Unknown` is reserved for orderly-shutdown and startup reconciliation;
    /// terminal transport errors retain `Dispatched` durably and are reported.
    pub async fn journal_unknown(&mut self, intent: &EffectIntent) -> ToolResult<()> {
        self.journal_outcome(intent, EffectOutcome::Unknown).await
    }

    /// Begins the brokered `web_fetch` effect (W-B, LW7): intent (URL in the
    /// summary and canonical arguments) → authorization under the
    /// `Network { host }` class → `Dispatched`. The daemon dispatcher owns
    /// the guarded HTTP work between this and [`EffectBroker::journal_outcome`]
    /// — the `spawn_subagent` begin/finish precedent.
    pub async fn begin_web_fetch(
        &mut self,
        operation: &crate::WebFetch,
        policy: &PermissionPolicy,
    ) -> ToolResult<EffectIntent> {
        self.begin(operation, policy).await
    }

    /// Begins one native computer action and transfers its cancellation token
    /// to broker ownership immediately after `Dispatched`. If core drops the
    /// dispatcher future on ESC, [`Self::close`] cancels the backend and
    /// terminalizes this exact effect as `Cancelled`, never `Unknown`.
    pub async fn begin_computer(
        &mut self,
        operation: &crate::ComputerOperation,
        policy: &PermissionPolicy,
        cancel: ComputerCancelToken,
    ) -> ToolResult<EffectIntent> {
        let intent = self.authorize_computer(operation, policy).await?;
        self.dispatch_computer(&intent, cancel).await?;
        Ok(intent)
    }

    /// Journals and authorizes a computer intent without crossing the
    /// `Dispatched` boundary. The daemon uses this seam to run native TCC
    /// preflight/prompt recovery only after Haider authorization, while
    /// keeping a parked OS grant restart-safe and honestly undispatched.
    pub async fn authorize_computer(
        &mut self,
        operation: &crate::ComputerOperation,
        policy: &PermissionPolicy,
    ) -> ToolResult<EffectIntent> {
        let intent = self.normalize(operation).await?;
        match self.authorize(&intent, policy).await? {
            AuthorizationVerdict::Allow | AuthorizationVerdict::PreAuthorized { .. } => Ok(intent),
            AuthorizationVerdict::Ask { menu } => Err(ToolError::AuthorizationRequired { menu }),
            AuthorizationVerdict::Deny { reason } => {
                Err(denied_effect_error(policy, &intent, reason))
            }
        }
    }

    /// Crosses the computer effect's durable dispatch boundary only after
    /// the platform preflight reports that its OS permission gate is open.
    pub async fn dispatch_computer(
        &mut self,
        intent: &EffectIntent,
        cancel: ComputerCancelToken,
    ) -> ToolResult<()> {
        self.journal_dispatched(intent).await?;
        self.computer_cancellations
            .insert(intent.effect.clone(), cancel);
        Ok(())
    }

    /// Signals only genuinely user-cancelled in-flight computer actions.
    /// Dispatcher close calls this when its turn's core cancellation token is
    /// set; ordinary close leaves abandoned effects for `Unknown` recovery.
    pub fn cancel_computer_actions(&mut self) {
        for cancel in self.computer_cancellations.values() {
            cancel.cancel();
        }
    }

    /// Signals only genuinely user-cancelled in-flight mobile actions.
    pub fn cancel_mobile_actions(&mut self) {
        for cancel in self.mobile_cancellations.values() {
            cancel.cancel();
        }
    }

    /// Journals and authorizes a mobile intent without crossing the durable
    /// dispatch boundary.
    pub async fn authorize_mobile(
        &mut self,
        operation: &crate::MobileOperation,
        policy: &PermissionPolicy,
    ) -> ToolResult<EffectIntent> {
        let intent = self.normalize(operation).await?;
        match self.authorize(&intent, policy).await? {
            AuthorizationVerdict::Allow | AuthorizationVerdict::PreAuthorized { .. } => Ok(intent),
            AuthorizationVerdict::Ask { menu } => Err(ToolError::AuthorizationRequired { menu }),
            AuthorizationVerdict::Deny { reason } => {
                Err(denied_effect_error(policy, &intent, reason))
            }
        }
    }

    /// Crosses the mobile effect's durable dispatch boundary and transfers
    /// cooperative cancellation ownership to the broker.
    pub async fn dispatch_mobile(
        &mut self,
        intent: &EffectIntent,
        cancel: MobileCancelToken,
    ) -> ToolResult<()> {
        self.journal_dispatched(intent).await?;
        self.mobile_cancellations
            .insert(intent.effect.clone(), cancel);
        Ok(())
    }

    /// Begins the short `AgentSpawn` effect. The caller must establish the
    /// child session and durable delegation link, then immediately call
    /// [`Self::finish_agent_spawn`]; child execution is not part of this
    /// effect's lifetime.
    pub async fn begin_agent_spawn(
        &mut self,
        operation: &crate::SpawnSubagent,
        policy: &PermissionPolicy,
    ) -> ToolResult<EffectIntent> {
        self.begin(operation, policy).await
    }

    /// Terminalizes the short spawn effect after durable establishment.
    pub async fn finish_agent_spawn(
        &mut self,
        intent: &EffectIntent,
        result: ToolResult<()>,
    ) -> ToolResult<()> {
        self.finish(intent, result).await
    }

    /// Runs intent → authorize for one operation and journals `Dispatched`
    /// iff the verdict is `Allow`. `Ask` and `Deny` become typed errors, so a
    /// tool built on `begin` cannot reach its side effect unauthorized.
    pub(crate) async fn begin<O>(
        &mut self,
        operation: &O,
        policy: &PermissionPolicy,
    ) -> ToolResult<EffectIntent>
    where
        O: EffectOperation,
    {
        self.begin_with_prompt_policy(operation, policy, true).await
    }

    pub(crate) async fn begin_with_prompt_policy<O: EffectOperation>(
        &mut self,
        operation: &O,
        policy: &PermissionPolicy,
        may_prompt: bool,
    ) -> ToolResult<EffectIntent> {
        let (intent, approval_preview, file_review_recipe) = self.prepare_intent(operation)?;
        // A follow-up must neither open a menu nor consume a pending answer.
        if !may_prompt
            && (policy.decision(&intent) != PolicyDecision::Allow
                || self.one_shot_rules.iter().any(|rule| {
                    rule.class == intent.class && rule.args_digest == intent.args_digest
                }))
        {
            return Err(ToolError::PermissionDenied {
                reason: "read requires permission".into(),
            });
        }
        match self.authorization_decision(&intent, policy) {
            PolicyDecision::Allow => {
                let verdict = AuthorizationVerdict::Allow;
                self.journal
                    .append_phases(vec![
                        EffectPhase::Intent(intent.clone()),
                        EffectPhase::Authorized {
                            effect: intent.effect.clone(),
                            verdict,
                        },
                        EffectPhase::Dispatched {
                            effect: intent.effect.clone(),
                        },
                    ])
                    .await?;
                self.record_intent(
                    &intent,
                    LifecycleState::Dispatched,
                    &approval_preview,
                    file_review_recipe.as_ref(),
                );
                self.file_review_recipes.remove(&intent.effect);
                Ok(intent)
            }
            decision @ PolicyDecision::Ask => {
                self.append_phase(EffectPhase::Intent(intent.clone()))
                    .await?;
                self.record_intent(
                    &intent,
                    LifecycleState::Intent,
                    &approval_preview,
                    file_review_recipe.as_ref(),
                );
                let (verdict, pending_permission) = self.authorization_verdict(
                    &intent,
                    decision,
                    Some(&approval_preview),
                    file_review_recipe.as_ref(),
                )?;
                let AuthorizationVerdict::Ask { menu } = &verdict else {
                    unreachable!("Ask policy decision must yield an Ask verdict")
                };
                let menu = menu.clone();
                self.append_phase(EffectPhase::Authorized {
                    effect: intent.effect.clone(),
                    verdict: verdict.clone(),
                })
                .await?;
                self.record_authorization(&intent, &verdict, pending_permission)?;
                Err(ToolError::AuthorizationRequired { menu })
            }
            PolicyDecision::Deny { reason } => {
                self.append_phase(EffectPhase::Intent(intent.clone()))
                    .await?;
                self.record_intent(
                    &intent,
                    LifecycleState::Intent,
                    &approval_preview,
                    file_review_recipe.as_ref(),
                );
                let verdict = AuthorizationVerdict::Deny {
                    reason: reason.clone(),
                };
                self.append_phase(EffectPhase::Authorized {
                    effect: intent.effect.clone(),
                    verdict: verdict.clone(),
                })
                .await?;
                self.record_authorization(&intent, &verdict, None)?;
                Err(denied_effect_error(policy, &intent, reason))
            }
        }
    }

    /// Journals the terminal `Outcome` matching `result` (`Ok` → `Ok`, `Err`
    /// → `Failed`) and passes the result through unchanged.
    pub(crate) async fn finish<T>(
        &mut self,
        intent: &EffectIntent,
        result: ToolResult<T>,
    ) -> ToolResult<T> {
        let outcome = match &result {
            Ok(_) => EffectOutcome::Ok,
            Err(error) => EffectOutcome::Failed {
                error: error.to_string(),
            },
        };
        match self.dispatch_terminal(intent, outcome, None, None).await {
            Ok(()) => result,
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn finish_with_freshness<T>(
        &mut self,
        intent: &EffectIntent,
        result: ToolResult<T>,
        freshness: Option<FileFreshness>,
    ) -> ToolResult<T> {
        let outcome = match &result {
            Ok(_) => EffectOutcome::Ok,
            Err(error) => EffectOutcome::Failed {
                error: error.to_string(),
            },
        };
        match self
            .dispatch_terminal(intent, outcome, freshness, None)
            .await
        {
            Ok(()) => result,
            Err(error) => Err(error),
        }
    }

    pub(crate) fn effect_finish(&self, intent: &EffectIntent) -> EffectFinish {
        EffectFinish {
            journal: self.journal.clone(),
            intent: intent.clone(),
        }
    }

    pub(crate) async fn require_checkpoint_support(&self, external_cas: bool) -> ToolResult<()> {
        self.journal.require_checkpoint_support(external_cas).await
    }

    pub(crate) fn register_finalizer<F>(&mut self, finalizer: F) -> u64
    where
        F: Future<Output = Option<ToolError>> + Send + 'static,
    {
        self.next_finalizer += 1;
        let id = self.next_finalizer;
        self.finalizers.spawn(async move {
            let error = finalizer.await;
            (id, error)
        });
        id
    }

    pub(crate) fn observe_finalizer(&mut self, id: u64) {
        self.observed_finalizers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id);
    }

    pub(crate) fn finalizer_observer(&self, id: u64) -> FinalizerObserver {
        FinalizerObserver {
            id,
            observed: Arc::clone(&self.observed_finalizers),
        }
    }

    fn register_terminal_append(
        &mut self,
        claim: TerminalClaim,
        outcome: EffectOutcome,
        freshness: Option<FileFreshness>,
        workspace_mutation: Option<WorkspaceMutation>,
    ) -> (u64, tokio::sync::oneshot::Receiver<ToolResult<()>>) {
        let (result_sender, result_receiver) = tokio::sync::oneshot::channel();
        let id = self.register_finalizer(async move {
            let result = claim
                .append(outcome, freshness, workspace_mutation, None)
                .await;
            let error = result.as_ref().err().cloned();
            let _ = result_sender.send(result);
            error
        });
        (id, result_receiver)
    }

    async fn dispatch_terminal(
        &mut self,
        intent: &EffectIntent,
        outcome: EffectOutcome,
        freshness: Option<FileFreshness>,
        workspace_mutation: Option<WorkspaceMutation>,
    ) -> ToolResult<()> {
        let Some(claim) = self.journal.claim_terminal(intent)? else {
            return Ok(());
        };
        let (id, result) =
            self.register_terminal_append(claim, outcome, freshness, workspace_mutation);
        match result.await {
            Ok(result) => {
                self.observe_finalizer(id);
                result
            }
            Err(error) => Err(ToolError::Runtime {
                message: format!("terminal outcome finalizer failed: {error}"),
            }),
        }
    }

    async fn drain_finalizers(&mut self, errors: &mut Vec<ToolError>) {
        while let Some(finalizer) = self.finalizers.join_next().await {
            match finalizer {
                Ok((id, Some(error)))
                    if !self
                        .observed_finalizers
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .contains(&id) =>
                {
                    errors.push(error);
                }
                Ok(_) => {}
                Err(error) => errors.push(ToolError::Runtime {
                    message: format!("effect finalizer task failed: {error}"),
                }),
            }
        }
    }

    async fn append_phase(&self, phase: EffectPhase) -> ToolResult<()> {
        self.journal.append_phase(phase).await
    }

    fn require_state(&self, effect: &EffectId, expected: LifecycleState) -> ToolResult<()> {
        self.journal.require_state(effect, expected)
    }

    fn require_recorded_intent(&self, intent: &EffectIntent) -> ToolResult<EffectIntent> {
        self.journal.require_recorded_intent(intent)
    }

    fn set_state(&self, effect: &EffectId, state: LifecycleState) -> ToolResult<()> {
        self.journal.set_state(effect, state)
    }

    fn permission_menu_for(
        &mut self,
        intent: &EffectIntent,
        prepared_preview: Option<&[String]>,
        prepared_file_review: Option<&FileReviewRecipe>,
    ) -> ToolResult<Menu> {
        self.next_menu += 1;
        let mut body = prepared_preview
            .map(<[String]>::to_vec)
            .or_else(|| self.approval_previews.get(&intent.effect).cloned())
            .unwrap_or_else(|| vec![intent.summary.clone()]);
        body.push(format!("Effect class: {:?}", intent.class));
        if intent.class == EffectClass::ProcessExec {
            body.push(
                "Approve for this session allows only this exact command shape \
                 (shell program, canonical cwd, and environment allowlist)."
                    .into(),
            );
        } else {
            body.push(format!(
                "Approve for this session allows the {:?} class until the session ends.",
                intent.class
            ));
        }
        let file_review = prepared_file_review
            .cloned()
            .or_else(|| self.file_review_recipes.get(&intent.effect).cloned())
            .map(|recipe| {
                crate::filesystem::build_permission_file_review(
                    &self.workspace_root,
                    &intent.effect,
                    recipe,
                )
            })
            .transpose()?;
        Ok(Menu {
            id: MenuId::new(format!(
                "permission-{}-{}-{}-{}",
                self.session_id.as_str(),
                self.worker_generation,
                self.started_at_ms,
                self.next_menu
            )),
            kind: MenuKind::Permission {
                effect_summary: intent.summary.clone(),
                file_review,
            },
            title: format!("Allow {}?", intent.summary),
            body,
            options: vec![
                permission_option(
                    "approve_once",
                    "Approve once",
                    "Run only this exact requested effect.",
                    DecisionKind::AllowOnce,
                ),
                permission_option(
                    "approve_for_session",
                    "Approve for this session",
                    "Allow this stated scope until the session ends.",
                    DecisionKind::AllowAlways,
                ),
                permission_option(
                    "deny",
                    "Deny",
                    "Do not run this effect.",
                    DecisionKind::RejectOnce,
                ),
            ],
            blocking: true,
            scope: MenuScope::Session,
            origin: "effect_broker".into(),
            ttl_ms: None,
            timeout_option: None,
        })
    }

    /// Consumes (single use) a stored menu decision for this exact class and
    /// digest. A current explicit/hard policy deny wins first; otherwise this
    /// committed user decision precedes ordinary and autonomous allows.
    fn take_one_shot_decision(&mut self, intent: &EffectIntent) -> Option<PolicyDecision> {
        let index = self.one_shot_rules.iter().position(|rule| {
            rule.class == intent.class && rule.args_digest == intent.args_digest
        })?;
        Some(self.one_shot_rules.remove(index).decision)
    }
}

fn finish_close(
    report: EffectBrokerCloseReport,
    mut errors: Vec<ToolError>,
    terminal_errors: Vec<(EffectId, ToolError)>,
) -> Result<EffectBrokerCloseReport, EffectBrokerCloseError> {
    errors.extend(
        terminal_errors
            .into_iter()
            .map(|(effect, error)| ToolError::Runtime {
                message: format!("effect {effect} terminal journal append failed: {error}"),
            }),
    );
    let mut unique = Vec::new();
    for error in errors {
        if !unique
            .iter()
            .any(|existing: &ToolError| existing.to_string() == error.to_string())
        {
            unique.push(error);
        }
    }
    if unique.is_empty() {
        Ok(report)
    } else {
        Err(EffectBrokerCloseError {
            report,
            errors: unique,
        })
    }
}

fn permission_option(key: &str, label: &str, detail: &str, decision: DecisionKind) -> MenuOption {
    MenuOption {
        key: key.into(),
        label: label.into(),
        detail: Some(detail.into()),
        decision: Some(decision),
    }
}

fn selected_decision(menu: &Menu, answer: &MenuAnswer) -> ToolResult<DecisionKind> {
    let option = match &answer.option_key {
        Some(key) => menu
            .options
            .iter()
            .find(|option| &option.key == key)
            .ok_or_else(|| ToolError::InvalidMenuAnswer {
                menu: menu.id.clone(),
                message: format!("unknown option key `{key}`"),
            })?,
        None => usize::try_from(answer.option_index)
            .ok()
            .and_then(|index| menu.options.get(index))
            .ok_or_else(|| ToolError::InvalidMenuAnswer {
                menu: menu.id.clone(),
                message: format!("option index {} is out of range", answer.option_index),
            })?,
    };
    option.decision.ok_or_else(|| ToolError::InvalidMenuAnswer {
        menu: menu.id.clone(),
        message: format!("option `{}` has no decision", option.key),
    })
}

fn unix_time_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    u64::try_from(millis).unwrap_or(u64::MAX)
}

fn canonical_json(value: Value) -> ToolResult<Vec<u8>> {
    serde_json::to_vec(&canonicalize(value)).map_err(|error| ToolError::InvalidArgument {
        message: format!("effect arguments are not canonicalizable JSON: {error}"),
    })
}

/// Sorts object keys recursively. Array order is semantic and preserved.
fn canonicalize(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.into_iter().map(canonicalize).collect()),
        Value::Object(values) => {
            let mut entries: Vec<_> = values.into_iter().collect();
            entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));
            let mut canonical = Map::new();
            for (key, value) in entries {
                canonical.insert(key, canonicalize(value));
            }
            Value::Object(canonical)
        }
        scalar => scalar,
    }
}

#[cfg(test)]
#[path = "broker_tests.rs"]
mod broker_tests;
