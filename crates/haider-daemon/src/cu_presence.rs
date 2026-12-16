//! Daemon owner of the computer-use presence indicator and its Stop control.
//!
//! One process-wide [`CuPresence`] drives the platform-neutral
//! [`PresenceMachine`] and routes its commands to one renderer per surface:
//!
//! * `Screen` — the desktop overlay helper process
//!   (`haiderd --cu-presence-overlay`), spawned on the first CU action and
//!   closed (stdin EOF) when presence retires;
//! * `Phone` — the connected Android APK, which draws its own accessibility
//!   overlay from the requests it serves; the daemon only tells it when the
//!   run's presence ended (`presence.end`);
//! * `Browser` — reserved for the webextract-2 browser adapter, which
//!   registers a renderer with [`CuPresence::register_renderer`].
//!
//! Stop, from any surface, flips the in-flight action's cancel token at once,
//! refuses every later CU action of that run, and submits the run's
//! receipt-backed `TurnCancelCommand` — the same cancellation authority the
//! TUI's ESC (`turn.cancel`) uses.

use haider_protocol::computer::ComputerAction;
use haider_protocol::mobile::MobileAction;
use haider_tools::presence::{
    CONCEAL_ACK_SEQ_START, CONCEAL_ACK_TIMEOUT, POINTER_ACK_TIMEOUT, PRESENCE_IDLE_TIMEOUT,
    PRESENCE_STARTUP_TIMEOUT, PresenceCommand, PresenceEndReason, PresenceEvent, PresenceMachine,
    PresenceMark, PresencePoint, PresenceRefusal, PresenceSurface,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// Invoked (outside every presence lock) when the human stops a run.
pub(crate) type StopHook = Arc<dyn Fn() + Send + Sync>;
/// Receives events a renderer reports (Stop, Ack, errors).
pub(crate) type EventSink = Arc<dyn Fn(PresenceEvent) + Send + Sync>;
/// Creates a renderer for one surface, or `None` when that surface cannot
/// render here (no helper, headless, disconnected APK).
pub(crate) type RendererFactory =
    Arc<dyn Fn(EventSink) -> Option<Box<dyn PresenceRenderer>> + Send + Sync>;
/// Receipt time of confirmed UI retirement; a closed None is not proof.
pub(crate) type Retirement = tokio::sync::watch::Receiver<Option<Instant>>;

#[derive(Default)]
struct RetiringSurface {
    pending: Vec<Retirement>,
    completed_at: Option<Instant>,
}

impl RetiringSurface {
    fn refresh(&mut self) {
        let mut completed_at = self.completed_at;
        self.pending.retain(|retired| {
            if let Some(at) = *retired.borrow() {
                completed_at = Some(completed_at.map_or(at, |previous| previous.max(at)));
                false
            } else {
                true
            }
        });
        self.completed_at = completed_at;
    }

    fn confirmed_before(&self, limit: Instant) -> bool {
        self.completed_at.is_none_or(|at| at <= limit)
            && self
                .pending
                .iter()
                .all(|retired| retired.borrow().is_some_and(|at| at <= limit))
    }
}

/// One live rendering of a surface.
pub(crate) trait PresenceRenderer: Send {
    /// Enqueues one command in order. `false` means the renderer is gone.
    /// The controller holds its state lock here; implementations must not
    /// perform blocking I/O (the desktop helper uses a writer thread).
    fn send(&mut self, command: &PresenceCommand) -> bool;
    /// Whether [`PresenceEvent::Ack`] replies are produced for pointers.
    fn acknowledges_pointers(&self) -> bool {
        false
    }
    /// Whether this renderer's UI can appear in the model's screenshots, so
    /// it must be concealed around each capture (Linux notification, or a
    /// helper whose OS refused capture exclusion).
    fn capturable(&self) -> bool {
        false
    }
    /// A cold process reports Ready before its conceal-ack deadline starts.
    /// In-process renderers are ready immediately by default.
    fn readiness(&self) -> Option<tokio::sync::watch::Receiver<Option<Instant>>> {
        None
    }
    /// Retires the renderer after its final `Hide`.
    fn close(&mut self) {}
    /// Asynchronous retirement completes only once this renderer can no
    /// longer enter a capture. None means close retired it synchronously.
    fn retirement(&self) -> Option<Retirement> {
        None
    }
}

struct LeaseHooks {
    stop: StopHook,
    in_flight: Option<StopHook>,
}

/// Shared capture ownership for one surface (verifier finding B2 on
/// 8c614f6c). Every model-facing capture holds the surface concealed; the
/// FIRST holder sends Conceal, the LAST one to retire sends Reveal, so
/// overlapping captures from different sessions never reveal each other's
/// capture, and a capture cancelled while awaiting its ack still retires.
struct CaptureConceal {
    holders: usize,
    /// A Conceal is in effect on the current renderer (Reveal owed).
    sent: bool,
    /// The sole Conceal whose acknowledgement may release this hold.
    outstanding_seq: Option<u64>,
    /// Whether the current Conceal has been acknowledged.
    acked: tokio::sync::watch::Sender<bool>,
    /// Retained after Ack so readiness and receipts stay bound to this request.
    request: Option<(u64, Instant)>,
    acked_at: Option<Instant>,
    failed: bool,
}

impl Default for CaptureConceal {
    fn default() -> Self {
        Self {
            holders: 0,
            sent: false,
            outstanding_seq: None,
            acked: tokio::sync::watch::Sender::new(false),
            request: None,
            acked_at: None,
            failed: false,
        }
    }
}

/// A coherent snapshot of the current helper and its Conceal request.
/// Changes wake the waiter so it cannot keep a retired helper's Ready.
struct CaptureWait {
    request: Option<(u64, Instant)>,
    changes: tokio::sync::watch::Receiver<bool>,
    ready: Option<tokio::sync::watch::Receiver<Option<Instant>>>,
    retiring: Vec<Retirement>,
    retired_at: Option<Instant>,
    failed: bool,
}

struct State {
    machine: PresenceMachine<String>,
    hooks: HashMap<String, LeaseHooks>,
    renderers: BTreeMap<PresenceSurface, Box<dyn PresenceRenderer>>,
    acks: HashMap<u64, (PresenceSurface, oneshot::Sender<()>)>,
    captures: BTreeMap<PresenceSurface, CaptureConceal>,
    /// Outstanding Conceal sequence numbers and their surface.
    conceal_acks: HashMap<u64, PresenceSurface>,
    /// Removed renderers may still own visible UI while their cleanup runs.
    retiring: BTreeMap<PresenceSurface, RetiringSurface>,
}

/// Process-wide presence controller.
pub(crate) struct CuPresence {
    state: StdMutex<State>,
    factories: StdMutex<BTreeMap<PresenceSurface, RendererFactory>>,
    ticker_running: AtomicBool,
    tick_interval: Duration,
    /// Conceal acks use their own sequence space, disjoint from pointers.
    next_conceal_seq: std::sync::atomic::AtomicU64,
    /// Test seam: how long a run's Stop hook waits before submitting its turn
    /// cancellation (zero in production). Models a slow cancel commit so the
    /// Stop-refusal path is observable before the cancellation lands.
    stop_cancel_delay: StdMutex<Duration>,
    #[cfg(test)]
    fixture_pointer_ack_timeout: StdMutex<Option<Duration>>,
    #[cfg(test)]
    fixture_conceal_ack_timeout: StdMutex<Option<Duration>>,
    #[cfg(test)]
    fixture_startup_timeout: StdMutex<Option<Duration>>,
    #[cfg(test)]
    fixture_clock: AtomicBool,
    me: Weak<CuPresence>,
}

impl CuPresence {
    pub(crate) fn new(idle_timeout: Duration, tick_interval: Duration) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            state: StdMutex::new(State {
                machine: PresenceMachine::new(idle_timeout),
                hooks: HashMap::new(),
                renderers: BTreeMap::new(),
                acks: HashMap::new(),
                captures: BTreeMap::new(),
                conceal_acks: HashMap::new(),
                retiring: BTreeMap::new(),
            }),
            factories: StdMutex::new(BTreeMap::new()),
            ticker_running: AtomicBool::new(false),
            tick_interval,
            next_conceal_seq: std::sync::atomic::AtomicU64::new(CONCEAL_ACK_SEQ_START),
            stop_cancel_delay: StdMutex::new(Duration::ZERO),
            #[cfg(test)]
            fixture_pointer_ack_timeout: StdMutex::new(None),
            #[cfg(test)]
            fixture_conceal_ack_timeout: StdMutex::new(None),
            #[cfg(test)]
            fixture_startup_timeout: StdMutex::new(None),
            #[cfg(test)]
            fixture_clock: AtomicBool::new(false),
            me: me.clone(),
        })
    }

    fn now(&self) -> Instant {
        #[cfg(test)]
        if self.fixture_clock.load(Ordering::Relaxed) {
            return tokio::time::Instant::now().into_std();
        }
        Instant::now()
    }

    /// Pair controller receipts and deadlines with paused Tokio timers.
    /// In-process fixtures deliver their events on this same runtime;
    /// real pipe readers retain the production standard clock.
    #[cfg(test)]
    pub(crate) fn set_clock_for_test(&self) {
        self.fixture_clock.store(true, Ordering::Relaxed);
    }

    /// Keep real pipe setup separate from the controlled startup policy tests.
    #[cfg(all(test, unix))]
    pub(crate) fn set_startup_timeout_for_test(&self, timeout: Duration) {
        *lock(&self.fixture_startup_timeout) = Some(timeout);
    }

    /// Delays every Stop hook's turn cancellation (tests only).
    /// Its desktop dispatcher caller is not compiled for Android targets;
    /// host tests still exercise it with android-standalone enabled.
    #[cfg(all(test, not(target_os = "android")))]
    pub(crate) fn set_stop_cancel_delay(&self, delay: Duration) {
        *lock(&self.stop_cancel_delay) = delay;
    }

    /// Installs (or replaces) the renderer factory for `surface`. The
    /// webextract-2 browser adapter plugs in here for `Browser`.
    pub(crate) fn register_renderer(&self, surface: PresenceSurface, factory: RendererFactory) {
        lock(&self.factories).insert(surface, factory);
    }

    /// Real-store fixtures that press Stop must own the parked-ack window.
    /// Production and the virtual-clock policy probes retain the 250 ms bound.
    #[cfg(test)]
    pub(crate) fn set_pointer_ack_timeout_for_test(&self, timeout: Duration) {
        *lock(&self.fixture_pointer_ack_timeout) = Some(timeout);
    }

    #[cfg(test)]
    pub(crate) fn set_conceal_ack_timeout_for_test(&self, timeout: Duration) {
        *lock(&self.fixture_conceal_ack_timeout) = Some(timeout);
    }

    fn event_sink(&self, surface: PresenceSurface) -> EventSink {
        let me = self.me.clone();
        Arc::new(move |event| {
            if let Some(presence) = me.upgrade() {
                presence.on_event(surface, event);
            }
        })
    }

    /// Starts one CU action. On success returns an optional acknowledgement
    /// the caller should await (bounded) before posting pointer input.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin(
        &self,
        key: &str,
        surface: PresenceSurface,
        mark: PresenceMark,
        point: Option<PresencePoint>,
        stop: StopHook,
        in_flight: StopHook,
        actor: Option<haider_tools::presence::PresenceActor>,
    ) -> Result<Option<oneshot::Receiver<()>>, PresenceRefusal> {
        let mut state = lock(&self.state);
        let (seq, commands) = state.machine.begin_action_as(
            key.to_owned(),
            surface,
            mark,
            point,
            self.now(),
            actor,
        )?;
        state.hooks.insert(
            key.to_owned(),
            LeaseHooks {
                stop,
                in_flight: Some(in_flight),
            },
        );
        self.dispatch(&mut state, commands);
        let ack = if mark.posts_pointer_input()
            && state
                .renderers
                .get(&surface)
                .is_some_and(|renderer| renderer.acknowledges_pointers())
        {
            let (sender, receiver) = oneshot::channel();
            state.acks.insert(seq, (surface, sender));
            Some(receiver)
        } else {
            None
        };
        drop(state);
        self.ensure_ticker();
        Ok(ack)
    }

    /// The action begun for `key` finished; its idle window starts now.
    pub(crate) fn finish(&self, key: &str) {
        let mut state = lock(&self.state);
        state.machine.finish_action(&key.to_owned(), self.now());
        if let Some(hooks) = state.hooks.get_mut(key) {
            hooks.in_flight = None;
        }
    }

    /// The run behind `key` ended.
    pub(crate) fn end(&self, key: &str, reason: PresenceEndReason) {
        let mut state = lock(&self.state);
        state.hooks.remove(key);
        let commands = state.machine.end(&key.to_owned(), reason);
        self.dispatch(&mut state, commands);
    }

    /// The human pressed Stop on `surface`. Returns how many runs were
    /// stopped. Hooks run after the state lock is released.
    pub(crate) fn stop(&self, surface: PresenceSurface) -> usize {
        let mut state = lock(&self.state);
        let (keys, commands) = state.machine.stop(surface);
        let mut run_hooks = Vec::with_capacity(keys.len());
        for key in &keys {
            if let Some(hooks) = state.hooks.get(key) {
                // Flip the in-flight action's token BEFORE `dispatch` below
                // releases any pending pointer acknowledgement: an action
                // waiting on that ack must observe cancellation the moment
                // it resumes, never a window in which it could execute.
                if let Some(in_flight) = &hooks.in_flight {
                    in_flight();
                }
                run_hooks.push(Arc::clone(&hooks.stop));
            }
        }
        self.dispatch(&mut state, commands);
        drop(state);
        for stop in &run_hooks {
            stop();
        }
        tracing::info!(surface = ?surface, runs = keys.len(), "computer-use presence Stop pressed");
        keys.len()
    }

    /// Sends Conceal to `surface`'s renderer if it is capturable, and marks
    /// the Conceal as owed a Reveal. Returns false if a capturable renderer
    /// rejected it, so a recreated renderer is retired before any Show.
    /// Caller holds the state lock.
    fn send_conceal(&self, state: &mut State, surface: PresenceSurface) -> bool {
        let capturable = state
            .renderers
            .get(&surface)
            .is_some_and(|renderer| renderer.capturable());
        if !capturable {
            // A replacement whose UI is excluded owes no Conceal Ack, and
            // must not inherit a retired helper's failed request.
            state.conceal_acks.retain(|_, pending| *pending != surface);
            let capture = state.captures.entry(surface).or_default();
            capture.sent = false;
            capture.outstanding_seq = None;
            capture.request = None;
            capture.acked_at = None;
            capture.failed = false;
            capture.acked.send_replace(true);
            return true;
        }
        // Stay in the Conceal sequence range even at u64 rollover. A pointer
        // acknowledgement must never alias a Conceal acknowledgement.
        let seq = self
            .next_conceal_seq
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                Some(if current == u64::MAX {
                    CONCEAL_ACK_SEQ_START
                } else {
                    current + 1
                })
            })
            .unwrap_or(CONCEAL_ACK_SEQ_START);
        let sent_at = self.now();
        let sent = state
            .renderers
            .get_mut(&surface)
            .is_some_and(|renderer| renderer.send(&PresenceCommand::Conceal { surface, seq }));
        if sent {
            state.conceal_acks.retain(|_, pending| *pending != surface);
            state.conceal_acks.insert(seq, surface);
            let capture = state.captures.entry(surface).or_default();
            capture.sent = true;
            capture.outstanding_seq = Some(seq);
            capture.failed = false;
            capture.request = Some((seq, sent_at));
            capture.acked_at = None;
            capture.acked.send_replace(false);
        }
        sent
    }

    /// Takes one capture hold on `surface`, synchronously (so a caller that
    /// is cancelled right afterwards still releases it). The first holder
    /// conceals. Returns a receiver to await the Conceal's ack, if one is
    /// outstanding.
    pub(crate) fn begin_capture(
        &self,
        surface: PresenceSurface,
    ) -> Option<tokio::sync::watch::Receiver<bool>> {
        let mut state = lock(&self.state);
        let first = {
            let capture = state.captures.entry(surface).or_default();
            capture.holders += 1;
            if capture.holders == 1 {
                capture.failed = false;
            }
            capture.holders == 1
        };
        if first && !self.send_conceal(&mut state, surface) {
            // A renderer that cannot accept Conceal must not remain on
            // screen while the capture proceeds without an ack.
            if let Some(mut renderer) = state.renderers.remove(&surface) {
                retire_renderer(&mut state.retiring, surface, renderer.as_mut());
            }
            state.conceal_acks.retain(|_, pending| *pending != surface);
            let capture = state.captures.entry(surface).or_default();
            capture.failed = true;
            capture.acked.send_replace(true);
        }
        let capture = state.captures.entry(surface).or_default();
        (capture.sent && !*capture.acked.borrow()).then(|| capture.acked.subscribe())
    }

    /// Releases one capture hold; the last holder reveals.
    pub(crate) fn end_capture(&self, surface: PresenceSurface) {
        let mut state = lock(&self.state);
        let reveal = {
            let Some(capture) = state.captures.get_mut(&surface) else {
                return;
            };
            capture.holders = capture.holders.saturating_sub(1);
            if capture.holders == 0 {
                capture.outstanding_seq = None;
            }
            capture.holders == 0 && std::mem::take(&mut capture.sent)
        };
        if reveal && let Some(renderer) = state.renderers.get_mut(&surface) {
            let _ = renderer.send(&PresenceCommand::Reveal { surface });
        }
    }

    fn capture_wait(&self, surface: PresenceSurface) -> Option<CaptureWait> {
        let mut state = lock(&self.state);
        for retiring in state.retiring.values_mut() {
            retiring.refresh();
        }
        let capture = state.captures.get(&surface)?;
        Some(CaptureWait {
            request: capture.request,
            changes: capture.acked.subscribe(),
            ready: state
                .renderers
                .get(&surface)
                .and_then(|renderer| renderer.readiness()),
            retiring: state
                .retiring
                .get(&surface)
                .map(|retiring| retiring.pending.clone())
                .unwrap_or_default(),
            retired_at: state
                .retiring
                .get(&surface)
                .and_then(|retiring| retiring.completed_at),
            failed: capture.failed,
        })
    }

    /// None means the renderer or its pending retirements changed while waiting.
    fn capture_verified(
        &self,
        surface: PresenceSurface,
        request: Option<(u64, Instant)>,
        deadline: Instant,
        limit: Instant,
    ) -> Option<bool> {
        let state = lock(&self.state);
        let capture = state.captures.get(&surface)?;
        if capture.request != request
            || state
                .retiring
                .get(&surface)
                .is_some_and(|retiring| !retiring.confirmed_before(limit))
        {
            return None;
        }
        Some(
            !capture.failed
                && (!capture.sent
                    || (*capture.acked.borrow()
                        && capture
                            .acked_at
                            .is_some_and(|acked_at| acked_at <= deadline))),
        )
    }

    fn fail_capture_seq(&self, surface: PresenceSurface, seq: u64) {
        let mut state = lock(&self.state);
        if state.conceal_acks.get(&seq) != Some(&surface)
            || state
                .captures
                .get(&surface)
                .is_none_or(|capture| capture.outstanding_seq != Some(seq))
        {
            return;
        }
        if let Some(capture) = state.captures.get_mut(&surface) {
            capture.failed = true;
            capture.acked.send_replace(true);
        }
    }

    /// A timeout from a retired helper must not poison its replacement.
    fn fail_capture_wait(&self, surface: PresenceSurface, request: Option<(u64, Instant)>) -> bool {
        let mut state = lock(&self.state);
        let Some(capture) = state.captures.get_mut(&surface) else {
            return false;
        };
        if capture.request != request {
            return false;
        }
        capture.failed = true;
        capture.acked.send_replace(true);
        true
    }

    /// Number of capture holds on `surface` (tests).
    #[cfg(test)]
    pub(crate) fn capture_holders(&self, surface: PresenceSurface) -> usize {
        lock(&self.state)
            .captures
            .get(&surface)
            .map_or(0, |capture| capture.holders)
    }

    pub(crate) fn is_stopped(&self, key: &str) -> bool {
        lock(&self.state).machine.is_stopped(&key.to_owned())
    }

    #[cfg(test)]
    pub(crate) fn is_shown(&self, surface: PresenceSurface) -> bool {
        lock(&self.state).machine.is_shown(surface)
    }

    fn on_event(&self, surface: PresenceSurface, event: PresenceEvent) {
        match event {
            PresenceEvent::Stop => {
                self.stop(surface);
            }
            PresenceEvent::Ack { seq } => {
                let received_at = self.now();
                let mut state = lock(&self.state);
                if state
                    .acks
                    .get(&seq)
                    .is_some_and(|(owner, _)| *owner == surface)
                {
                    if let Some((_, sender)) = state.acks.remove(&seq) {
                        let _ = sender.send(());
                    }
                } else if state.conceal_acks.get(&seq) == Some(&surface)
                    && state
                        .captures
                        .get(&surface)
                        .is_some_and(|capture| capture.sent && capture.outstanding_seq == Some(seq))
                {
                    state.conceal_acks.remove(&seq);
                    if let Some(capture) = state.captures.get_mut(&surface) {
                        capture.outstanding_seq = None;
                        capture.acked_at = Some(received_at);
                        capture.acked.send_replace(true);
                    }
                }
            }
            PresenceEvent::ConcealFailed { seq, message } => {
                tracing::warn!(%message, surface = ?surface, seq, "presence conceal verification failed");
                self.fail_capture_seq(surface, seq);
            }
            PresenceEvent::Ready {
                platform,
                capture_excluded,
            } => {
                tracing::debug!(%platform, capture_excluded, surface = ?surface, "presence renderer ready");
            }
            PresenceEvent::Error { message } => {
                tracing::debug!(%message, surface = ?surface, "presence renderer reported");
            }
        }
    }

    fn tick(&self) -> bool {
        let mut state = lock(&self.state);
        let commands = state.machine.tick(self.now());
        self.dispatch(&mut state, commands);
        let live = state.machine.has_leases();
        if !live {
            state.hooks.clear();
        }
        live
    }

    fn ensure_ticker(&self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self.ticker_running.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = self.me.clone();
        let interval = self.tick_interval;
        handle.spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let Some(presence) = me.upgrade() else { return };
                if !presence.tick() {
                    presence.ticker_running.store(false, Ordering::Release);
                    // A begin() racing this exit re-arms through the swap.
                    if !lock(&presence.state).machine.has_leases()
                        || presence.ticker_running.swap(true, Ordering::AcqRel)
                    {
                        return;
                    }
                }
            }
        });
    }

    fn dispatch(&self, state: &mut State, commands: Vec<PresenceCommand>) {
        for command in commands {
            let surface = command.surface();
            let mut initialized = true;
            if let std::collections::btree_map::Entry::Vacant(slot) = state.renderers.entry(surface)
            {
                // Only a Show or a Pointer on a surface that should be
                // visible (its renderer died mid-session) creates one.
                if !matches!(
                    command,
                    PresenceCommand::Show { .. } | PresenceCommand::Pointer { .. }
                ) {
                    continue;
                }
                let factory = lock(&self.factories).get(&surface).cloned();
                let Some(mut renderer) =
                    factory.and_then(|factory| factory(self.event_sink(surface)))
                else {
                    continue;
                };
                let held = state
                    .captures
                    .get(&surface)
                    .is_some_and(|capture| capture.holders > 0);
                if !held
                    && matches!(command, PresenceCommand::Pointer { .. })
                    && !renderer.send(&PresenceCommand::Show {
                        surface,
                        label: surface.badge_label().to_owned(),
                    })
                {
                    retire_renderer(&mut state.retiring, surface, renderer.as_mut());
                    continue;
                }
                slot.insert(renderer);
                // A renderer recreated during a capture must be concealed
                // BEFORE its first Show/Pointer, so it cannot flash in the
                // in-flight screenshot even for one frame.
                if held {
                    initialized = self.send_conceal(state, surface);
                    if initialized && matches!(command, PresenceCommand::Pointer { .. }) {
                        initialized = state.renderers.get_mut(&surface).is_some_and(|renderer| {
                            renderer.send(&PresenceCommand::Show {
                                surface,
                                label: surface.badge_label().to_owned(),
                            })
                        });
                    }
                }
            }
            let alive = initialized
                && state
                    .renderers
                    .get_mut(&surface)
                    .is_some_and(|renderer| renderer.send(&command));
            if !alive || matches!(command, PresenceCommand::Hide { .. }) {
                if let Some(mut renderer) = state.renderers.remove(&surface) {
                    retire_renderer(&mut state.retiring, surface, renderer.as_mut());
                }
                // Pending acknowledgements can no longer arrive; release any
                // capture waiting on this renderer's Conceal ack.
                state.acks.retain(|_, (owner, _)| *owner != surface);
                state.conceal_acks.retain(|_, pending| *pending != surface);
                if let Some(capture) = state.captures.get_mut(&surface) {
                    capture.sent = false;
                    capture.outstanding_seq = None;
                    capture.failed = true;
                    capture.acked.send_replace(true);
                }
            }
        }
    }
}

fn retire_renderer(
    retiring: &mut BTreeMap<PresenceSurface, RetiringSurface>,
    surface: PresenceSurface,
    renderer: &mut dyn PresenceRenderer,
) {
    renderer.close();
    let retiring = retiring.entry(surface).or_default();
    if let Some(retired) = renderer.retirement() {
        retiring.pending.push(retired);
    }
    retiring.refresh();
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The daemon-wide controller with the production renderers installed.
pub(crate) fn global() -> &'static Arc<CuPresence> {
    static GLOBAL: OnceLock<Arc<CuPresence>> = OnceLock::new();
    GLOBAL.get_or_init(|| {
        let presence = CuPresence::new(PRESENCE_IDLE_TIMEOUT, Duration::from_secs(1));
        presence.register_renderer(
            PresenceSurface::Screen,
            Arc::new(|sink| overlay::spawn(sink).map(|process| Box::new(process) as _)),
        );
        presence.register_renderer(
            PresenceSurface::Phone,
            Arc::new(|_sink| Some(Box::new(ApkPresenceRenderer) as _)),
        );
        presence
    })
}

/// The APK draws its overlay itself from the requests it serves; it only
/// needs to learn that the run's presence ended.
struct ApkPresenceRenderer;

impl PresenceRenderer for ApkPresenceRenderer {
    fn send(&mut self, command: &PresenceCommand) -> bool {
        if let PresenceCommand::Hide { reason, .. } = command {
            crate::mobile_transport::send_presence_end(*reason);
        }
        true
    }
}

/// One dispatcher's (run's) presence membership.
pub(crate) struct PresenceLease {
    key: String,
    presence: Arc<CuPresence>,
    stop: StopHook,
    ended: AtomicBool,
    /// 973-activity-icons: the subagent driving this run, named on the
    /// overlay badge (`🖥️ Ammar is using your screen`). `None` for the main
    /// thread, which keeps the generic badge.
    actor: Option<haider_tools::presence::PresenceActor>,
}

/// Finishes the action when dropped, including on cancellation.
pub(crate) struct ActionGuard<'a> {
    lease: &'a PresenceLease,
}

impl Drop for ActionGuard<'_> {
    fn drop(&mut self) {
        self.lease.presence.finish(&self.lease.key);
    }
}

/// Whether an overlay badge leads with the activity emoji (see
/// [`PresenceLease::with_actor`]).
pub(crate) fn overlay_emoji(override_value: Option<&str>, no_color: bool) -> bool {
    haider_protocol::activity::ActivityDisplay::resolve(override_value, None, no_color, None)
        == haider_protocol::activity::ActivityDisplay::Emoji
}

impl PresenceLease {
    pub(crate) fn new(presence: Arc<CuPresence>, key: String, stop: StopHook) -> Self {
        Self {
            key,
            presence,
            stop,
            ended: AtomicBool::new(false),
            actor: None,
        }
    }

    /// Name the subagent driving this run on any badge it raises.
    ///
    /// Emoji rule (973-activity-icons, F4 — documented choice): the overlay
    /// is a DAEMON surface shared by every client, so it cannot follow one
    /// TUI's `/icons` preference. It uses the daemon's own environment with
    /// the client resolution order minus the terminal heuristics:
    /// `HAIDER_ACTIVITY_ICONS` (`emoji`/`text`/`off`) wins, else `NO_COLOR`
    /// selects the plain label, else emoji. An auto-spawned daemon inherits
    /// both from the client that launched it.
    #[must_use]
    pub(crate) fn with_actor(mut self, name: Option<String>) -> Self {
        let override_value = std::env::var(haider_client::fleet::ACTIVITY_ICONS_ENV).ok();
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
        let emoji = overlay_emoji(override_value.as_deref(), no_color);
        self.actor = name
            .filter(|name| !name.trim().is_empty())
            .map(|name| haider_tools::presence::PresenceActor { name, emoji });
        self
    }

    /// Lease on `presence` (the daemon-wide [`global`] in production) whose Stop cancels `run_id`
    /// through the hub's receipt-backed turn cancellation.
    pub(crate) fn for_run(
        presence: Arc<CuPresence>,
        hub: crate::session_hub::SessionHub,
        session_id: haider_protocol::ids::SessionId,
        run_id: haider_protocol::ids::RunId,
    ) -> Self {
        let key = format!("{session_id}/{run_id}");
        let delay = *lock(&presence.stop_cancel_delay);
        let stop = run_cancel_hook(hub, session_id, run_id, delay);
        Self::new(presence, key, stop)
    }

    async fn begin(
        &self,
        surface: PresenceSurface,
        mark: PresenceMark,
        point: Option<PresencePoint>,
        in_flight: StopHook,
    ) -> Result<ActionGuard<'_>, PresenceRefusal> {
        let ack = self.presence.begin(
            &self.key,
            surface,
            mark,
            point,
            Arc::clone(&self.stop),
            in_flight,
            self.actor.clone(),
        )?;
        let guard = ActionGuard { lease: self };
        if let Some(ack) = ack {
            // Bounded: a slow or dead overlay never blocks control.
            let timeout = POINTER_ACK_TIMEOUT;
            #[cfg(test)]
            let timeout = lock(&self.presence.fixture_pointer_ack_timeout).unwrap_or(timeout);
            let _ = tokio::time::timeout(timeout, ack).await;
            // Stop may have landed while we waited (it also releases the
            // ack): re-check so a stopped run's click is never posted.
            if self.presence.is_stopped(&self.key) {
                return Err(PresenceRefusal::Stopped);
            }
        }
        Ok(guard)
    }

    /// Presence for one desktop `computer` action.
    pub(crate) async fn begin_computer(
        &self,
        action: &ComputerAction,
        point: Option<PresencePoint>,
        cancel: &haider_tools::ComputerCancelToken,
    ) -> Result<ActionGuard<'_>, PresenceRefusal> {
        let cancel = cancel.clone();
        self.begin(
            PresenceSurface::Screen,
            PresenceMark::for_computer_action(action),
            point,
            Arc::new(move || cancel.cancel()),
        )
        .await
    }

    /// Presence for one `mobile` action; `Ok(None)` for actions that do not
    /// operate the phone's screen (SMS reads, app listing).
    pub(crate) async fn begin_mobile(
        &self,
        action: &MobileAction,
        cancel: &haider_tools::MobileCancelToken,
    ) -> Result<Option<ActionGuard<'_>>, PresenceRefusal> {
        let Some(mark) = PresenceMark::for_mobile_action(action) else {
            return Ok(None);
        };
        let cancel = cancel.clone();
        self.begin(
            PresenceSurface::Phone,
            mark,
            None,
            Arc::new(move || cancel.cancel()),
        )
        .await
        .map(Some)
    }

    /// Conceals capturable presence UI (Linux notification popup, refused
    /// Windows exclusion, or macOS evidence panels) for one model-facing
    /// screenshot. Failed or missing verification refuses the capture.
    ///
    /// The capture hold — and the guard that releases it — is taken
    /// synchronously, BEFORE the first await: if the caller is cancelled
    /// while waiting for the helper's ack (Esc, Stop), dropping this future
    /// drops the guard and the indicator is revealed (unless another capture
    /// still holds the surface).
    pub(crate) async fn conceal_for_capture(&self) -> Result<RevealGuard, String> {
        let started_at = self.presence.now();
        let startup_timeout = PRESENCE_STARTUP_TIMEOUT;
        #[cfg(test)]
        let startup_timeout =
            lock(&self.presence.fixture_startup_timeout).unwrap_or(startup_timeout);
        let ack_timeout = CONCEAL_ACK_TIMEOUT;
        #[cfg(test)]
        let ack_timeout = lock(&self.presence.fixture_conceal_ack_timeout).unwrap_or(ack_timeout);
        // Recreation can rebind readiness, but cannot extend this call forever.
        let limit = started_at + startup_timeout + ack_timeout;
        let _ = self.presence.begin_capture(PresenceSurface::Screen);
        let guard = RevealGuard {
            presence: Arc::clone(&self.presence),
            surface: PresenceSurface::Screen,
        };
        'capture: loop {
            let Some(mut wait) = self.presence.capture_wait(PresenceSurface::Screen) else {
                break;
            };
            if wait.failed || wait.retired_at.is_some_and(|at| at > limit) {
                break;
            }
            // A replacement's Ack says nothing about an old helper that is
            // still exiting. Wait outside the state lock, including when
            // the replacement is excluded or there is no current renderer.
            for retired in &mut wait.retiring {
                tokio::select! {
                    _ = wait.changes.changed() => continue 'capture,
                    result = tokio::time::timeout_at(
                        limit.into(), retired.wait_for(|retired| retired.is_some()),
                    ) => if !matches!(result, Ok(Ok(at)) if at.is_some_and(|at| at <= limit)) {
                        break 'capture;
                    },
                }
            }
            let sent_at = wait.request.map_or(started_at, |(_, sent_at)| sent_at);
            let startup_deadline = (sent_at + startup_timeout).min(limit);
            let ready_at = match wait.ready.as_mut() {
                Some(ready) if self.presence.now() >= limit => match *ready.borrow() {
                    Some(at) if at <= startup_deadline => Some(at),
                    _ => break,
                },
                Some(ready) => tokio::select! {
                    _ = wait.changes.changed() => continue,
                    result = tokio::time::timeout_at(
                        startup_deadline.into(), ready.wait_for(|ready| ready.is_some()),
                    ) => match result {
                        // Receipt time remains authoritative when the waiter
                        // resumes after a late Ready has already been buffered.
                        Ok(Ok(at)) if at.is_some_and(|at| at <= startup_deadline) => *at,
                        _ => {
                            if self.presence.now() >= limit {
                                break;
                            }
                            if self.presence.fail_capture_wait(PresenceSurface::Screen, wait.request) {
                                break;
                            }
                            continue;
                        }
                    },
                },
                None => None,
            };
            let deadline = (ready_at.map_or(sent_at, |ready_at| ready_at.max(sent_at))
                + ack_timeout)
                .min(limit);
            match self.presence.capture_verified(
                PresenceSurface::Screen,
                wait.request,
                deadline,
                limit,
            ) {
                Some(true) => return Ok(guard),
                None if self.presence.now() >= limit => break,
                None => continue,
                Some(false) => {}
            }
            // This caller's restart budget must not fail another holder
            // whose later capture still has time to verify the new helper.
            if self.presence.now() >= limit {
                break;
            }
            if self.presence.now() >= deadline {
                if self
                    .presence
                    .fail_capture_wait(PresenceSurface::Screen, wait.request)
                {
                    break;
                }
                continue;
            }
            tokio::select! {
                _ = wait.changes.changed() => {},
                _ = tokio::time::sleep_until(deadline.into()) => {},
            }
            // Re-check receipts before failing: an on-time Ack may have been
            // buffered while the waiter was delayed past the deadline.
        }
        Err("presence panels could not be verified absent from the capture".into())
    }

    /// Whether the human already stopped this run. Checked right after
    /// authorization so a stopped run never even dispatches another action.
    pub(crate) fn is_stopped(&self) -> bool {
        self.presence.is_stopped(&self.key)
    }

    /// The run ended; retire its presence.
    pub(crate) fn end(&self, cancelled: bool) {
        if self.ended.swap(true, Ordering::AcqRel) {
            return;
        }
        let reason = if cancelled {
            PresenceEndReason::Cancelled
        } else {
            PresenceEndReason::RunEnded
        };
        self.presence.end(&self.key, reason);
    }
}

/// One capture hold; releasing the last hold reveals the surface.
pub(crate) struct RevealGuard {
    presence: Arc<CuPresence>,
    surface: PresenceSurface,
}

impl Drop for RevealGuard {
    fn drop(&mut self) {
        self.presence.end_capture(self.surface);
    }
}

impl Drop for PresenceLease {
    fn drop(&mut self) {
        self.end(false);
    }
}

/// Stop → the run's receipt-backed `TurnCancelCommand`, the same authority
/// as the client's `turn.cancel`.
fn run_cancel_hook(
    hub: crate::session_hub::SessionHub,
    session_id: haider_protocol::ids::SessionId,
    run_id: haider_protocol::ids::RunId,
    delay: Duration,
) -> StopHook {
    let runtime = tokio::runtime::Handle::try_current().ok();
    Arc::new(move || {
        let Some(runtime) = runtime.as_ref() else {
            return;
        };
        let hub = hub.clone();
        let session_id = session_id.clone();
        let run_id = run_id.clone();
        runtime.spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let request_json = serde_json::json!({
                "session_id": session_id,
                "run_id": run_id,
                "reason": "cu-presence-stop",
            })
            .to_string();
            let command = haider_core::TurnCancelCommand {
                command_id: format!("cu-presence-stop-{run_id}"),
                request_digest: crate::delegation::digest_bytes(request_json.as_bytes()),
                request_json,
                session_id: session_id.clone(),
                worker_generation: hub.worker_generation(),
                run_id: run_id.clone(),
                cancelling_event_id: haider_protocol::ids::EventId::new(format!(
                    "cu-presence-stop-cancelling-{run_id}"
                )),
                device_id: hub.device_id(),
            };
            match hub.cancel_internal_turn(command).await {
                Ok(_) => tracing::info!(%session_id, %run_id, "presence Stop cancelled the run"),
                Err(error) => {
                    tracing::info!(%session_id, %run_id, ?error, "presence Stop found no active run to cancel");
                }
            }
        });
    })
}

/// Desktop overlay helper process management.
mod overlay {
    use super::{EventSink, PresenceRenderer};
    use haider_tools::presence::{PresenceCommand, PresenceEvent, presence_helper_command};
    use std::io::{BufRead as _, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::time::{Duration, Instant};

    const READY_UNKNOWN: u8 = 0;
    const READY_EXCLUDED: u8 = 1;
    const READY_CAPTURABLE: u8 = 2;

    /// What the helper's `Ready` said about capture exclusion.
    ///
    /// Until `Ready` arrives the helper's UI is treated as CAPTURABLE: the
    /// helper is spawned by the run's first action, usually a screenshot,
    /// and its popup/windows may already be on screen before `Ready` is read.
    /// The conceal is queued on stdin after `Show`, so the helper handles it
    /// in order; an excluded helper simply acks it.
    #[derive(Debug)]
    pub(super) struct ReadyState {
        exclusion: AtomicU8,
        ready: tokio::sync::watch::Sender<Option<Instant>>,
    }

    impl Default for ReadyState {
        fn default() -> Self {
            Self {
                exclusion: AtomicU8::new(READY_UNKNOWN),
                ready: tokio::sync::watch::Sender::new(None),
            }
        }
    }

    impl ReadyState {
        pub(super) fn record(&self, event: &PresenceEvent) {
            self.record_using_clock(event, Instant::now);
        }

        #[cfg(test)]
        pub(super) fn record_at_for_test(&self, event: &PresenceEvent, at: Instant) {
            self.record_using_clock(event, || at);
        }

        fn record_using_clock(&self, event: &PresenceEvent, now: impl FnOnce() -> Instant) {
            if let PresenceEvent::Ready {
                capture_excluded, ..
            } = event
            {
                let state = if *capture_excluded {
                    READY_EXCLUDED
                } else {
                    READY_CAPTURABLE
                };
                self.ready.send_if_modified(|ready| {
                    if ready.is_some() {
                        return false;
                    }
                    // Ready describes this helper once. A duplicate cannot
                    // change capture exclusion after a hold was admitted.
                    self.exclusion.store(state, Ordering::Release);
                    *ready = Some(now());
                    true
                });
            }
        }

        pub(super) fn capturable(&self) -> bool {
            self.exclusion.load(Ordering::Acquire) != READY_EXCLUDED
        }

        pub(super) fn readiness(&self) -> tokio::sync::watch::Receiver<Option<Instant>> {
            self.ready.subscribe()
        }
    }

    pub(super) struct OverlayProcess {
        child: Option<Child>,
        stdin: Option<std::sync::mpsc::Sender<PresenceCommand>>,
        ready: Arc<ReadyState>,
        retired: Option<super::Retirement>,
    }

    #[cfg(test)]
    impl OverlayProcess {
        pub(super) fn with_sender(sender: std::sync::mpsc::Sender<PresenceCommand>) -> Self {
            Self::with_ready_state_for_test(sender, Arc::new(ReadyState::default()))
        }

        pub(super) fn with_ready_state_for_test(
            sender: std::sync::mpsc::Sender<PresenceCommand>,
            ready: Arc<ReadyState>,
        ) -> Self {
            Self {
                child: None,
                stdin: Some(sender),
                ready,
                retired: None,
            }
        }
    }

    pub(super) fn spawn(sink: EventSink) -> Option<OverlayProcess> {
        let (program, args) = presence_helper_command()?;
        spawn_program(&program, &args, sink)
    }

    pub(super) fn spawn_program(
        program: &std::path::Path,
        args: &[String],
        sink: EventSink,
    ) -> Option<OverlayProcess> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                tracing::warn!(?error, helper = %program.display(), "computer-use presence overlay could not start");
                return None;
            }
        };
        let stdin = child.stdin.take();
        let stdout = child.stdout.take()?;
        let ready = Arc::new(ReadyState::default());
        let reader_ready = Arc::clone(&ready);
        let reader_sink = Arc::clone(&sink);
        let reader = std::thread::Builder::new()
            .name("cu-presence-events".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    match serde_json::from_str::<PresenceEvent>(line.trim()) {
                        Ok(event) => {
                            reader_ready.record(&event);
                            reader_sink(event);
                        }
                        Err(error) => tracing::debug!(?error, "unparseable presence overlay event"),
                    }
                }
            });
        if reader.is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        let stdin = match stdin.and_then(|stdin| spawn_writer(stdin, sink.clone()).ok()) {
            Some(stdin) => stdin,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        };
        Some(OverlayProcess {
            child: Some(child),
            stdin: Some(stdin),
            ready,
            retired: None,
        })
    }

    /// Ordered writes happen on this thread, never while CuPresence holds
    /// its state lock. Dropping the last sender drains commands and closes
    /// stdin; the child reaper bounds a helper stuck reading its pipe.
    pub(super) fn spawn_writer(
        mut writer: impl std::io::Write + Send + 'static,
        sink: EventSink,
    ) -> std::io::Result<std::sync::mpsc::Sender<PresenceCommand>> {
        let (sender, receiver) = std::sync::mpsc::channel::<PresenceCommand>();
        std::thread::Builder::new()
            .name("cu-presence-writes".into())
            .spawn(move || {
                for command in receiver {
                    let Ok(line) = serde_json::to_string(&command) else {
                        continue;
                    };
                    if let Err(error) = writeln!(writer, "{line}").and_then(|()| writer.flush()) {
                        if let PresenceCommand::Conceal { seq, .. } = command {
                            sink(PresenceEvent::ConcealFailed {
                                seq,
                                message: format!("presence stdin failed: {error}"),
                            });
                        }
                        break;
                    }
                }
            })?;
        Ok(sender)
    }

    impl PresenceRenderer for OverlayProcess {
        fn send(&mut self, command: &PresenceCommand) -> bool {
            self.stdin
                .as_ref()
                .is_some_and(|sender| sender.send(command.clone()).is_ok())
        }

        fn readiness(&self) -> Option<tokio::sync::watch::Receiver<Option<Instant>>> {
            Some(self.ready.readiness())
        }

        fn acknowledges_pointers(&self) -> bool {
            true
        }

        fn capturable(&self) -> bool {
            self.ready.capturable()
        }

        fn retirement(&self) -> Option<super::Retirement> {
            self.retired.clone()
        }

        fn close(&mut self) {
            // EOF on stdin is the helper's exit signal.
            self.stdin.take();
            if let Some(child) = self.child.take() {
                let (retired, receipt) = tokio::sync::watch::channel(None);
                self.retired = Some(receipt);
                // Keep ownership recoverable if the OS cannot start a reaper.
                let child = Arc::new(super::StdMutex::new(Some(child)));
                let reaper_child = Arc::clone(&child);
                let reaper_receipt = retired.clone();
                if let Err(error) = std::thread::Builder::new()
                    .name("cu-presence-reap".into())
                    .spawn(move || {
                        let Some(mut child) = super::lock(&reaper_child).take() else {
                            return;
                        };
                        let deadline = Instant::now() + Duration::from_secs(2);
                        loop {
                            if let Ok(Some(status)) = child.try_wait() {
                                confirm_retirement(&reaper_receipt, status);
                                return;
                            }
                            let remaining = deadline.saturating_duration_since(Instant::now());
                            if remaining.is_zero() {
                                break;
                            }
                            std::thread::sleep(remaining.min(Duration::from_millis(50)));
                        }
                        let _ = child.kill();
                        if let Ok(status) = child.wait() {
                            confirm_retirement(&reaper_receipt, status);
                        }
                    })
                {
                    tracing::warn!(?error, "presence helper reaper could not start");
                    if let Some(mut child) = super::lock(&child).take() {
                        let _ = child.kill();
                        // Never wait for process I/O under the presence lock.
                        // An unconfirmed/closed None receipt refuses captures.
                        if let Ok(Some(status)) = child.try_wait() {
                            confirm_retirement(&retired, status);
                        }
                    }
                }
            }
        }
    }

    fn confirm_retirement(
        retired: &tokio::sync::watch::Sender<Option<Instant>>,
        status: std::process::ExitStatus,
    ) {
        // Native windows die with their process. Linux notifications belong
        // to the notification server: only the helper's successful, verified
        // cleanup exit proves their retirement; killing it does not.
        if !cfg!(target_os = "linux") || status.success() {
            retired.send_replace(Some(Instant::now()));
        } else {
            tracing::warn!(
                ?status,
                "presence helper exit did not confirm notification cleanup"
            );
        }
    }

    impl Drop for OverlayProcess {
        fn drop(&mut self) {
            self.close();
        }
    }
}

#[cfg(test)]
#[path = "cu_presence_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "cu_presence_retirement_tests.rs"]
mod retirement_tests;
