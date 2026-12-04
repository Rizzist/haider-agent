//! The live IO shell (W3c3 M2) — the only part of live mode that awaits.
//!
//! [`LiveDriver`](crate::live::LiveDriver) is a pure state machine; this
//! module is the task that turns its [`LiveCommand`]s into real RPCs and
//! its inbound frames into [`LiveReply`]s. Splitting them is what makes the
//! working set, the reconnect cursors, the launcher order and the menu
//! coordinates testable without a daemon.
//!
//! ## Why the link owns the connection
//!
//! Reconnection is a CALLER primitive in `haider-client`: the client never
//! redials silently, it reports a typed [`DisconnectReason`] and the caller
//! dials again. This task is that caller. It holds the connection, redials
//! with bounded backoff, and reports both edges (`Disconnected`,
//! `Reconnected`) to the UI loop as ordinary replies — so the driver's
//! resume path is exercised by the same code in tests and in production.
//!
//! ## The two orderings this task exists to preserve
//!
//! A request has a SEND half and a WAIT half, and they have opposite needs.
//! The wait must be concurrent — a slow response must never stall event
//! forwarding, because events are how the transcript stays live while a
//! mutation is in flight. The send must be SEQUENTIAL, because the driver
//! emits `[Detach, Attach]` as one ordered vector for a 17th-slot eviction
//! and the daemon rejects the attach at `max_attachments_per_connection` if
//! it arrives first. So [`issue`] awaits `begin_request` INLINE (the frame
//! is on the wire before the next command is looked at) and spawns only
//! `PendingResponse::wait` (review W3c3 P1-3).
//!
//! The second ordering is in the REPLY stream: the attach response must
//! reach the driver before the first event for the attachment it names, or
//! the driver rejects that event as an unknown attachment id and it is lost
//! forever. The daemon's own register→replay seam gets this right on the
//! wire, but the response travelled through a spawned task while events
//! travelled through the select loop, so the two raced here. The link now
//! HOLDS attachment-scoped replies while any attach response is outstanding
//! and flushes them in order once none is (review W3c3 P1-2).

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use haider_client::{ClientConfig, ClientError, ResolvedProfile, RpcClient};
use haider_rpc::{AttachMode, RequestBody, ResponseBody, WireFrame};
use tokio::sync::{Mutex, mpsc};

use crate::live::{LiveCommand, LiveReply};

/// Bounded redial backoff: the daemon may be draining, restarting, or being
/// replaced by a newer version. We keep trying, never faster than this.
const REDIAL_MIN: Duration = Duration::from_millis(200);
const REDIAL_MAX: Duration = Duration::from_secs(5);

/// Channel depth for commands and replies. Both are UI-paced.
const LINK_CAPACITY: usize = 256;
const MAX_LINK_STARTS: u8 = 2;

/// How many attachment-scoped replies the link will hold behind an
/// outstanding attach response before it gives up and reports a gap.
///
/// The barrier exists to fix an ordering race, not to become a second
/// unbounded buffer: an attach response that never lands (a wedged daemon)
/// must not grow this queue without limit. Overflowing it publishes
/// [`LiveReply::EventsLost`] and drops the queue, because a drop the driver
/// can see costs one reattach, and a drop it cannot see costs a transcript
/// that is silently wrong.
#[doc(hidden)]
pub const HELD_REPLY_CAP: usize = 512;

/// A live link: send [`LiveCommand`]s, receive [`LiveReply`]s.
pub struct Link {
    pub commands: mpsc::Sender<LiveCommand>,
    pub replies: mpsc::Receiver<LiveReply>,
    /// What the daemon advertised at handshake (W5e-1b feature gating).
    pub daemon_features: std::collections::BTreeSet<String>,
    pub daemon_version: String,
    pub client_version: String,
    pub daemon_protocol: u32,
    task: tokio::task::JoinHandle<()>,
}

impl Link {
    /// Start the link over an already-negotiated connection.
    #[must_use]
    pub fn start(client: RpcClient, profile: ResolvedProfile, config: ClientConfig) -> Self {
        // Capture the handshake facts BEFORE the client moves into the task.
        let daemon_features = client.welcome().features.iter().cloned().collect();
        let daemon_version = client.welcome().daemon_version.clone();
        let daemon_protocol = client.welcome().protocol;
        let client_version = config.client_version.clone();
        let (commands_tx, commands_rx) = mpsc::channel(LINK_CAPACITY);
        let (replies_tx, replies) = mpsc::channel(LINK_CAPACITY);
        let task = tokio::spawn(supervise_link(
            client,
            profile,
            config,
            Arc::new(Mutex::new(commands_rx)),
            replies_tx,
        ));
        Self {
            commands: commands_tx,
            replies,
            daemon_features,
            daemon_version,
            client_version,
            daemon_protocol,
            task,
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Restarts the whole Link future once if it panics. Socket disconnects are
/// handled inside `run_link`; this outer boundary is for an unexpected task
/// death that would otherwise only close the reply channel. The command
/// receiver lives outside the child so queued durable command ids survive.
async fn supervise_link(
    initial_client: RpcClient,
    profile: ResolvedProfile,
    config: ClientConfig,
    commands: Arc<Mutex<mpsc::Receiver<LiveCommand>>>,
    replies: mpsc::Sender<LiveReply>,
) {
    let mut client = Some(initial_client);
    for start in 1..=MAX_LINK_STARTS {
        let active = match client.take() {
            Some(client) => client,
            None => match haider_client::connect(&profile.endpoint_path, config.clone()).await {
                Ok(connected) => connected.client,
                Err(error) => {
                    let _ = replies
                        .send(LiveReply::SupervisorFailed {
                            component: "link",
                            reason: format!("bounded task restart could not reconnect: {error}"),
                        })
                        .await;
                    return;
                }
            },
        };
        let child = tokio::spawn(run_link(
            Arc::new(active),
            profile.clone(),
            config.clone(),
            Arc::clone(&commands),
            replies.clone(),
        ));
        match child.await {
            Ok(()) => return,
            Err(error) if error.is_panic() && start < MAX_LINK_STARTS => {
                if replies
                    .send(LiveReply::SupervisorRestarting {
                        component: "link",
                        attempt: start + 1,
                        max: MAX_LINK_STARTS,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Err(error) => {
                let _ = replies
                    .send(LiveReply::SupervisorFailed {
                        component: "link",
                        reason: format!(
                            "unexpected link task death after {start}/{MAX_LINK_STARTS} starts: {error}"
                        ),
                    })
                    .await;
                return;
            }
        }
    }
}

/// Child journals can advance without a parent envelope (for example a
/// monitor starts a later child run). Subscribe once per socket so those
/// heads reach the same single-flight fleet reconciliation as parent facts.
async fn watch_roster(client: &Arc<RpcClient>, replies: &mpsc::Sender<LiveReply>) {
    if !client
        .welcome()
        .features
        .contains(haider_rpc::FEATURE_SESSION_LIST_WATCH_V1)
    {
        return;
    }
    let pending = match client.begin_request(RequestBody::SessionListWatch {}).await {
        Ok(pending) => pending,
        Err(ClientError::Disconnected(_)) => return,
        Err(error) => {
            let _ = replies
                .send(LiveReply::Failed {
                    command_id: None,
                    code: "roster_watch_failed".into(),
                    message: error.to_string(),
                    retryable: false,
                    presentation: None,
                })
                .await;
            return;
        }
    };
    let replies = replies.clone();
    tokio::spawn(async move {
        match pending.wait().await {
            Ok(ResponseBody::SessionListWatch { .. }) | Err(ClientError::Disconnected(_)) => {}
            other => {
                let _ = replies
                    .send(LiveReply::Failed {
                        command_id: None,
                        code: "roster_watch_failed".into(),
                        message: format!("session roster watch failed: {other:?}"),
                        retryable: false,
                        presentation: None,
                    })
                    .await;
            }
        }
    });
}

async fn run_link(
    mut client: Arc<RpcClient>,
    profile: ResolvedProfile,
    config: ClientConfig,
    commands: Arc<Mutex<mpsc::Receiver<LiveCommand>>>,
    replies: mpsc::Sender<LiveReply>,
) {
    let Some(mut events) = client.take_events() else {
        let _ = replies
            .send(LiveReply::SupervisorFailed {
                component: "link",
                reason: "link event channel was unavailable at startup".into(),
            })
            .await;
        return;
    };
    // THE ATTACH BARRIER. Attach responses come back on their own channel so
    // the LINK publishes them, not the spawned task that waited for them:
    // that is the only place with a total order over both the response and
    // the events, and therefore the only place that can guarantee the
    // response goes first.
    let (mut attaches_tx, mut attaches_rx) = mpsc::channel::<Vec<LiveReply>>(LINK_CAPACITY);
    let mut outstanding_attaches: usize = 0;
    let mut held: VecDeque<LiveReply> = VecDeque::new();
    // Loss the barrier swallowed while an attach was outstanding; published
    // only when the barrier drains (review r2 NF-1).
    let mut deferred_loss: u64 = 0;
    // The client drops uncorrelated frames when its event channel is full
    // and counts them. Nothing used to read that counter, so a dropped final
    // envelope — the one with no later sequence to expose its hole — was
    // pure silence (review W3c3 P1-2).
    let mut lost_baseline = client.lost_events();
    let mut loss_fence: Option<(u64, usize)> = None;
    watch_roster(&client, &replies).await;
    loop {
        let lost = client.lost_events();
        // Preserve every frame queued before the observed loss. Waiting for
        // the channel to become empty would let continuous traffic from a
        // different attachment starve this notification. Freeze both the
        // loss count and the queue length, then report after that finite FIFO
        // prefix is forwarded. Later drops get their own prefix and report.
        if loss_fence.is_none() && lost > lost_baseline {
            loss_fence = Some((lost, events.len()));
        }
        if let Some((lost, 0)) = loss_fence {
            loss_fence = None;
            let reply = LiveReply::EventsLost {
                count: lost - lost_baseline,
            };
            lost_baseline = lost;
            if !deliver(
                reply,
                outstanding_attaches,
                &mut held,
                &mut deferred_loss,
                &replies,
            )
            .await
            {
                return;
            }
        }
        let dead = tokio::select! {
            command = async { commands.lock().await.recv().await } => {
                let Some(command) = command else { return };
                if matches!(command, LiveCommand::Reconnect) {
                    let _ = client.close();
                } else if issue(&client, command, &replies, &attaches_tx).await {
                    outstanding_attaches += 1;
                }
                None
            }
            settled = attaches_rx.recv() => {
                // `attaches_tx` is held right here, so the channel cannot
                // close; `None` is unreachable and harmless.
                for reply in settled.unwrap_or_default() {
                    if replies.send(reply).await.is_err() {
                        return;
                    }
                }
                outstanding_attaches = outstanding_attaches.saturating_sub(1);
                if outstanding_attaches == 0 {
                    while let Some(reply) = held.pop_front() {
                        if replies.send(reply).await.is_err() {
                            return;
                        }
                    }
                    // The barrier is drained and every attach outcome above
                    // is installed — NOW the swallowed loss is repairable:
                    // the driver's reattach walk includes the attachments
                    // those attaches just installed (review r2 NF-1).
                    if deferred_loss > 0 {
                        let count = deferred_loss;
                        deferred_loss = 0;
                        if replies.send(LiveReply::EventsLost { count }).await.is_err() {
                            return;
                        }
                    }
                }
                None
            }
            frame = events.recv() => match frame {
                Some(frame) => {
                    if let Some((_, remaining)) = loss_fence.as_mut() {
                        *remaining = remaining.saturating_sub(1);
                    }
                    for reply in map_frame(frame) {
                        if !deliver(
                            reply,
                            outstanding_attaches,
                            &mut held,
                            &mut deferred_loss,
                            &replies,
                        )
                        .await
                        {
                            return;
                        }
                    }
                    None
                }
                // The event channel closes with the connection.
                None => Some(client.disconnected().await),
            },
            reason = client.disconnected() => Some(reason),
        };
        let Some(reason) = dead else { continue };
        // A disconnect voids the barrier outright: every attachment died
        // with the socket, the reattach replays whatever the held replies
        // carried, and a stale attach response for the dead connection must
        // never be published as a live attachment. Replacing the channel
        // orphans the tasks still waiting on the old one.
        held.clear();
        loss_fence = None;
        outstanding_attaches = 0;
        // The disconnect reattach replays everything from applied cursors;
        // deferred loss is subsumed by it.
        deferred_loss = 0;
        let (fresh_tx, fresh_rx) = mpsc::channel::<Vec<LiveReply>>(LINK_CAPACITY);
        attaches_tx = fresh_tx;
        attaches_rx = fresh_rx;
        if replies
            .send(LiveReply::Disconnected {
                reason: reason.to_string(),
            })
            .await
            .is_err()
        {
            return;
        }
        // Redial. `ensure_daemon` is deliberately NOT used here: the daemon
        // was running a moment ago, and spawning a competitor while it
        // restarts is exactly what R8 forbids.
        let mut backoff = REDIAL_MIN;
        let mut attempt = 0_u8;
        const MAX_RESTARTS: u8 = 5;
        loop {
            attempt += 1;
            if replies
                .send(LiveReply::SupervisorRestarting {
                    component: "link",
                    attempt,
                    max: MAX_RESTARTS,
                })
                .await
                .is_err()
            {
                return;
            }
            match haider_client::connect(&profile.endpoint_path, config.clone()).await {
                Ok(connected) => {
                    let fresh = Arc::new(connected.client);
                    let Some(fresh_events) = fresh.take_events() else {
                        let _ = replies
                            .send(LiveReply::SupervisorFailed {
                                component: "link",
                                reason: "reconnected link had no event channel".into(),
                            })
                            .await;
                        return;
                    };
                    client = fresh;
                    events = fresh_events;
                    // A fresh client owns a fresh loss counter.
                    lost_baseline = client.lost_events();
                    // Round 3: the fresh welcome's capability facts land
                    // BEFORE Reconnected resumes any feature-gated work.
                    let handshake = LiveReply::Handshake {
                        features: client.welcome().features.iter().cloned().collect(),
                        version: client.welcome().daemon_version.clone(),
                        client_version: config.client_version.clone(),
                        protocol: client.welcome().protocol,
                    };
                    if replies.send(handshake).await.is_err() {
                        return;
                    }
                    watch_roster(&client, &replies).await;
                    if replies.send(LiveReply::Reconnected).await.is_err() {
                        return;
                    }
                    break;
                }
                Err(_) if attempt < MAX_RESTARTS => {
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(REDIAL_MAX);
                }
                Err(error) => {
                    let _ = replies
                        .send(LiveReply::SupervisorFailed {
                            component: "link",
                            reason: format!(
                                "bounded restart exhausted after {MAX_RESTARTS} attempts: {error}"
                            ),
                        })
                        .await;
                    return;
                }
            }
        }
    }
}

/// Whether a reply describes a specific ATTACHMENT and is therefore subject
/// to the attach barrier.
///
/// Connection-scoped news (`Draining`, a `ProtocolError` turned `Failed`)
/// is not: it names no attachment, so holding it behind one would delay a
/// drain notice for nothing. `EventsLost` IS attachment-scoped in effect —
/// it makes every held attachment reattach — so releasing it early would
/// make the driver drop the very attachments whose held events are about to
/// be flushed.
const fn attachment_scoped(reply: &LiveReply) -> bool {
    matches!(
        reply,
        LiveReply::Event { .. }
            | LiveReply::Lagged { .. }
            | LiveReply::CaughtUp { .. }
            | LiveReply::EventsLost { .. }
    )
}

/// Publish one inbound reply, or hold it behind an outstanding attach.
///
/// Returns `false` once the reply consumer is gone (the link is finished).
///
/// Public only so `tests/` can pin the overflow-deferral law at this seam
/// (the same precedent as [`CommandContext`]): a socket-driven flood cannot
/// deterministically overflow the barrier, because the client's own bounded
/// event channel drops first — a DIFFERENT loss class with its own report.
#[doc(hidden)]
pub async fn deliver(
    reply: LiveReply,
    outstanding_attaches: usize,
    held: &mut VecDeque<LiveReply>,
    deferred_loss: &mut u64,
    replies: &mpsc::Sender<LiveReply>,
) -> bool {
    if outstanding_attaches == 0 || !attachment_scoped(&reply) {
        return replies.send(reply).await.is_ok();
    }
    if held.len() >= HELD_REPLY_CAP {
        // The queue and the reply that overflowed it are both gone — but the
        // loss must NOT be published yet. An `EventsLost` sent while the
        // attach is still outstanding reaches a driver with no installed
        // attachment to repair, and the later `Attached` then paints a
        // surface whose replay and catch-up boundary were silently thrown
        // away (review r2 NF-1). Defer the count until the barrier drains:
        // the flush publishes it AFTER the attach outcome installs, so the
        // driver's reattach walk covers the fresh attachment too.
        *deferred_loss = deferred_loss.saturating_add(
            u64::try_from(held.len())
                .unwrap_or(u64::MAX)
                .saturating_add(1),
        );
        held.clear();
        return true;
    }
    held.push_back(reply);
    true
}

/// Perform one command, returning whether an ATTACH response is now
/// outstanding.
///
/// The write is awaited INLINE so commands reach the wire in the order the
/// driver emitted them; only the response wait is spawned, so a slow answer
/// still cannot stall event forwarding. An attach's replies are routed to
/// `attaches` instead of straight to `replies` so the link — the one place
/// with a total order over responses and events — publishes them itself.
async fn issue(
    client: &Arc<RpcClient>,
    command: LiveCommand,
    replies: &mpsc::Sender<LiveReply>,
    attaches: &mpsc::Sender<Vec<LiveReply>>,
) -> bool {
    if let LiveCommand::ResidentSessionBinding {
        session,
        worker_generation,
        binding_token,
    } = command
    {
        let _ = client
            .send_frame(WireFrame::ResidentSessionBinding {
                session_id: session,
                worker_generation,
                binding_token,
            })
            .await;
        return false;
    }
    // A menu answer is an UNCORRELATED frame by wire design (the durable
    // identity is its `command_id`). Its outcome arrives as the committed
    // `MenuAnswered` envelope, which is also what retires it from the
    // outbox — a correlated echo would be a second authority.
    if let LiveCommand::Answer {
        command_id,
        session,
        menu,
        request_seq,
        worker_generation,
        option_key,
        option_index,
        input,
    } = command
    {
        let frame = WireFrame::MenuAnswer {
            request_id: None,
            command_id,
            session_id: session,
            menu_id: menu,
            request_seq,
            worker_generation,
            option_key,
            option_index,
            input,
        };
        let _ = client.send_frame(frame).await;
        return false;
    }
    let context = CommandContext::of(&command);
    let missing_feature = command_required_features(&command)
        .iter()
        .copied()
        .find(|feature| !client.welcome().features.contains(*feature));
    if let Some(feature) = missing_feature {
        let message = if feature == haider_rpc::FEATURE_HELPER_STOP_V1 {
            haider_rpc::HELPER_STOP_UNSUPPORTED_MESSAGE.to_owned()
        } else {
            format!("connected daemon does not advertise {feature}")
        };
        if matches!(
            command,
            LiveCommand::Cancel { .. } | LiveCommand::AgentCancel { .. }
                | LiveCommand::CheckpointList { .. }
                | LiveCommand::CheckpointUndo { .. }
                | LiveCommand::CheckpointRedo { .. }
                | LiveCommand::CheckpointRollbackTurn { .. }
                | LiveCommand::ProviderSetTrust { .. }
                | LiveCommand::WorkspaceSet { .. }
                | LiveCommand::UsageResetApply { .. }
                // escretract: a retract MUST be answered. Falling through to
                // the bare `return false` would leave the durable command in
                // the outbox with nothing to retire it — resent and re-dropped
                // on every reconnect — while Esc silently did nothing. The
                // typed failure reaches the driver's retract fallback, which
                // turns it into the plain cancel an older daemon does serve.
                | LiveCommand::Retract { .. }
        ) {
            let _ = replies
                .send(LiveReply::Failed {
                    command_id: context.command_id.clone(),
                    code: if feature == haider_rpc::FEATURE_HELPER_STOP_V1 {
                        "protocol_mismatch"
                    } else {
                        "feature_missing"
                    }
                    .into(),
                    message,
                    retryable: false,
                    presentation: None,
                })
                .await;
        } else if let Some((generation, epoch)) = context.loom_authoring {
            let _ = replies
                .send(LiveReply::LoomAuthorFailed {
                    generation,
                    epoch,
                    message,
                })
                .await;
        } else if let Some(epoch) = context.loom_archive_epoch {
            let _ = replies
                .send(LiveReply::LoomArchiveFailed { epoch, message })
                .await;
        }
        return false;
    }
    let is_attach = context.attach.is_some();
    let body = request_body_for_features(command, &client.welcome().features);
    let pending = match client.begin_request(body).await {
        Ok(pending) => pending,
        // Nothing reached the wire, so nothing is outstanding. The outbox
        // resends under the same durable id on reconnect; reads are
        // reissued by the resume path.
        Err(ClientError::Disconnected(_)) => return false,
        Err(error) => {
            // An attach carries no command id, so the generic `Failed` can
            // never release the slot the driver claimed for it — a permanent
            // false in-flight latch (review r2 NF-2). The link knows which
            // session the attach was for; say so, permanently.
            let reply = if let Some(session) = context.attach.clone() {
                LiveReply::AttachFailed {
                    session,
                    code: "encode_failed".to_owned(),
                    message: error.to_string(),
                    retryable: false,
                }
            } else if let Some((generation, epoch)) = context.loom_authoring {
                LiveReply::LoomAuthorFailed {
                    generation,
                    epoch,
                    message: error.to_string(),
                }
            } else {
                LiveReply::Failed {
                    command_id: context.command_id.clone(),
                    code: "encode_failed".to_owned(),
                    message: error.to_string(),
                    retryable: false,
                    presentation: None,
                }
            };
            let _ = replies.send(reply).await;
            return false;
        }
    };
    let replies = replies.clone();
    let attaches = attaches.clone();
    tokio::spawn(async move {
        let mapped = match pending.wait().await {
            Ok(response) => map_response(&context, response),
            // The disconnect edge is reported by the link itself.
            Err(ClientError::Disconnected(_)) => Vec::new(),
            Err(error) => context.loom_authoring.map_or_else(
                || {
                    vec![LiveReply::Failed {
                        command_id: context.command_id.clone(),
                        code: "encode_failed".to_owned(),
                        message: error.to_string(),
                        retryable: false,
                        presentation: None,
                    }]
                },
                |(generation, epoch)| {
                    vec![LiveReply::LoomAuthorFailed {
                        generation,
                        epoch,
                        message: error.to_string(),
                    }]
                },
            ),
        };
        if is_attach {
            // Even an EMPTY vector must be delivered: it is what retires
            // the barrier for a failed or disconnected attach.
            let _ = attaches.send(mapped).await;
        } else {
            for reply in mapped {
                let _ = replies.send(reply).await;
            }
        }
    });
    is_attach
}

/// Features checked at the final send boundary. Durable commands can survive
/// reconnect in the outbox, so composer-time gating alone is insufficient.
#[must_use]
pub fn command_required_features(command: &LiveCommand) -> &'static [&'static str] {
    match command {
        LiveCommand::UsageResetApply { .. } => &[haider_rpc::FEATURE_USAGE_RESET_APPLY_V1],
        LiveCommand::Create { .. } => &[haider_rpc::FEATURE_MODEL_OUTPUT_LIMITS_V1],
        LiveCommand::LoomAuthorDraft { .. } | LiveCommand::LoomAuthorRevise { .. } => {
            &[haider_rpc::FEATURE_LOOM_AUTHORING_V1]
        }
        LiveCommand::LoomAuthorConfirm { .. } => &[
            haider_rpc::FEATURE_LOOM_AUTHORING_V1,
            haider_rpc::FEATURE_LOOM_REGISTRY_CAS_V1,
        ],
        LiveCommand::LoomValidate { .. } => &[haider_rpc::FEATURE_LOOM_VALIDATION_V1],
        LiveCommand::LoomArchive { .. } => &[haider_rpc::FEATURE_LOOM_REGISTRY_ARCHIVE_V1],
        LiveCommand::LoomInstallCancel { .. } => {
            &[haider_rpc::FEATURE_TYPED_AGENT_INSTALL_CANCEL_V1]
        }
        LiveCommand::LoomInstallStatus { .. } => &[haider_rpc::FEATURE_TYPED_AGENT_INSTALL_V1],
        LiveCommand::AgentCancel { .. } => &[
            haider_rpc::FEATURE_HELPER_STOP_V1,
            haider_rpc::FEATURE_AGENT_CANCEL_V1,
        ],
        LiveCommand::Cancel { .. } => &[haider_rpc::FEATURE_HELPER_STOP_V1],
        LiveCommand::Retract { .. } => &[
            haider_rpc::FEATURE_HELPER_STOP_V1,
            haider_rpc::FEATURE_TURN_RETRACT_V1,
        ],
        LiveCommand::CheckpointList { .. }
        | LiveCommand::CheckpointUndo { .. }
        | LiveCommand::CheckpointRedo { .. }
        | LiveCommand::CheckpointRollbackTurn { .. } => &[haider_rpc::FEATURE_CHECKPOINT_V1],
        LiveCommand::PeerList | LiveCommand::PeerSend { .. } => {
            &[haider_rpc::FEATURE_PEER_MESSAGING_V1]
        }
        LiveCommand::SshList { .. }
        | LiveCommand::SshSetScope { .. }
        | LiveCommand::SshTest { .. }
        | LiveCommand::SshRemove { .. }
        | LiveCommand::SshProfileStage { .. }
        | LiveCommand::SshAdd { .. }
        | LiveCommand::SshUpdate { .. }
        | LiveCommand::SshShellOpen { .. }
        | LiveCommand::SshShellInput { .. }
        | LiveCommand::SshShellResize { .. }
        | LiveCommand::SshShellEof { .. } => &[haider_rpc::FEATURE_SSH_PROFILES_V1],
        LiveCommand::ShellList | LiveCommand::ShellClose { .. } => {
            &[haider_rpc::FEATURE_SHELL_REGISTRY_V1]
        }
        // BOTH tokens: the method AND the additive prompt-selector shape.
        // A daemon serving only the former would read this request as a
        // fork with no coordinates at all, so the send-time gate refuses
        // rather than letting the wire decide.
        LiveCommand::SessionForkPrompt { .. } => &[
            haider_rpc::FEATURE_SESSION_FORK_V1,
            haider_rpc::FEATURE_SESSION_PROMPT_FORK_V1,
        ],
        LiveCommand::MonitorList { .. }
        | LiveCommand::MonitorRemove { .. }
        | LiveCommand::MonitorMutate { .. }
        | LiveCommand::MonitorWatch { .. } => &[haider_rpc::FEATURE_MONITOR_CONTROL_V1],
        LiveCommand::WorkspaceSet { .. } => &[haider_rpc::FEATURE_SESSION_WORKSPACE_SET_V1],
        LiveCommand::ProviderSetTrust { .. } | LiveCommand::LockdownStatus { .. } => {
            &[haider_rpc::FEATURE_PROVIDER_LOCKDOWN_V1]
        }
        LiveCommand::AccountListWatch => &[haider_rpc::FEATURE_ACCOUNT_LIST_WATCH_V1],
        _ => &[],
    }
}

/// Correlation retained for an in-flight checkpoint-list request.
type CheckpointListContext = (
    haider_protocol::ids::SessionId,
    Option<haider_protocol::ids::BranchId>,
    Option<String>,
    Vec<haider_protocol::ids::RunId>,
);

/// What a response needs from its request to be interpretable (the wire
/// deliberately does not echo, e.g., which session an attach was for).
///
/// Public only so `tests/` can pin the request/response mapping without a
/// daemon — the workspace forbids inline test modules, and an unmapped
/// response body is a silently swallowed reply.
pub struct CommandContext {
    list: bool,
    list_epoch: Option<u64>,
    catalog_epoch: Option<u64>,
    selection_connection_epoch: Option<u64>,
    /// The OAuth start's attempt id, so the reply is identity-tagged.
    pub oauth_attempt: Option<String>,
    command_id: Option<haider_rpc::CommandId>,
    /// Carried across `vault.stage` so the login that follows knows which
    /// account it is committing — and, since TUI6.4, WHICH ATTEMPT asked:
    /// the reply is identity-tagged from this context, so stage
    /// correlation never depends on reply ordering. Never a secret.
    login: Option<(String, Option<String>, u64)>,
    /// The session an ATTACH was for. An attach carries no durable command
    /// id, so without this a failure cannot be correlated back to the
    /// session it wedged (review P1-5).
    attach: Option<haider_protocol::ids::SessionId>,
    /// Owns the watch-adoption barrier across reconnects to the same session.
    surface_watch: Option<(haider_protocol::ids::SessionId, u64)>,
    checkpoint_list: Option<CheckpointListContext>,
    /// The provider a `provider.models_refresh` was for — the request has
    /// no durable id, and its failure must land on the PROVIDER ROW, not
    /// the status-bar flash (owner bug: boot-time auto-refresh of a dead
    /// probe provider flashed `provider_error` at the launcher).
    models_provider: Option<String>,
    custom_probe: Option<u64>,
    /// The `artifact.put` flight's client-side identity (B4b): the upload
    /// id and the ISSUING draft's surface key. The wire is receipt-free,
    /// so this context is the ONLY thing that can route the reply —
    /// success or error — back to the chip it belongs to.
    upload: Option<(u64, crate::app::DraftKey)>,
    /// This request was a `hooks.list` read (H4). The read carries no
    /// durable id, so its ERROR reply is identity-tagged from here — the
    /// failure lands on the hooks screen, never an uncorrelated flash.
    hooks_list: bool,
    /// This request was a `usage.report` read (U2). Same identity pattern
    /// as `hooks_list`: the error reply lands on the usage screen.
    usage_report: bool,
    usage_reset_session: Option<haider_protocol::ids::SessionId>,
    usage_history: bool,
    usage_today: bool,
    queue_list: bool,
    queue_mutation: Option<(haider_protocol::ids::EventId, bool)>,
    /// This request was a `session.fleet` read (fleet view). Same identity
    /// pattern: the error reply lands on the fleet screen.
    fleet: bool,
    /// The session a `graph.status` read was for (CG-M1). The response carries
    /// no session id, so this is the ONLY thing that tags the reduction back
    /// to its session (the stale-reply guard) and lands an error on the strip.
    graph: Option<haider_protocol::ids::SessionId>,
    /// Session identity for either workflow graph read. Both response bodies
    /// omit it, so stale-reply fencing depends on this request context.
    workflow_graph: Option<(
        haider_protocol::ids::SessionId,
        crate::live::WorkflowGraphRead,
    )>,
    /// This request was a transcription-secret RPC (T2). Same identity
    /// pattern: neither carries a durable command id, so the error reply
    /// is tagged with WHICH operation failed and lands on the talk flow.
    transcription: Option<crate::live::TranscriptionOp>,
    /// Round 4: the connection epoch a `loom.list` was issued under — the
    /// reply echoes it so a read that crossed a reconnect installs nothing.
    loom_epoch: Option<u64>,
    /// Epoch fence for one archive mutation. Kept distinct from loom.list so
    /// a conflict cannot masquerade as a failed inventory read.
    loom_archive_epoch: Option<u64>,
    /// This request belongs to the typed Loom authoring editor. These RPCs
    /// deliberately carry no durable command id, so a wire failure must be
    /// routed back to the editor to release its pending latch.
    loom_authoring: Option<(u64, u64)>,
    /// Exact job filter for an install-status read. The response can be
    /// empty, so the requested identity cannot be reconstructed from it.
    loom_install_status: Option<(u64, u64, String)>,
    ssh_stage: Option<crate::app::SshProfileMutation>,
    ssh_test: bool,
    ssh_shell_open: Option<u64>,
}

impl CommandContext {
    /// Capture everything the response will not carry back.
    #[must_use]
    pub fn of(command: &LiveCommand) -> Self {
        let oauth_attempt = match command {
            LiveCommand::OAuthStart { attempt_id, .. } => Some(attempt_id.clone()),
            _ => None,
        };
        Self {
            list: matches!(
                command,
                LiveCommand::List { .. } | LiveCommand::ListAt { .. }
            ),
            list_epoch: match command {
                LiveCommand::ListAt { epoch, .. } => Some(*epoch),
                _ => None,
            },
            catalog_epoch: match command {
                LiveCommand::AccountListAt { epoch }
                | LiveCommand::ProviderListAt { epoch }
                | LiveCommand::RefreshProviderModelsAt { epoch, .. } => Some(*epoch),
                _ => None,
            },
            selection_connection_epoch: match command {
                LiveCommand::SelectModel {
                    connection_epoch, ..
                } => Some(*connection_epoch),
                _ => None,
            },
            command_id: command.command_id().cloned(),
            login: match command {
                LiveCommand::Stage {
                    provider,
                    alias,
                    attempt,
                    ..
                }
                | LiveCommand::LoginApi {
                    provider,
                    alias,
                    attempt,
                    ..
                } => Some((provider.clone(), alias.clone(), *attempt)),
                _ => None,
            },
            oauth_attempt,
            custom_probe: match command {
                LiveCommand::ProbeCustomModels { attempt, .. } => Some(*attempt),
                _ => None,
            },
            models_provider: match command {
                LiveCommand::RefreshProviderModels { provider }
                | LiveCommand::RefreshProviderModelsAt { provider, .. } => Some(provider.clone()),
                _ => None,
            },
            attach: match command {
                LiveCommand::Attach { session, .. }
                | LiveCommand::AttachWithOrigin { session, .. } => Some(session.clone()),
                _ => None,
            },
            surface_watch: match command {
                LiveCommand::SurfaceWatch { session, epoch } => Some((session.clone(), *epoch)),
                _ => None,
            },
            checkpoint_list: match command {
                LiveCommand::CheckpointList {
                    session,
                    branch,
                    rollback,
                    runs,
                    ..
                } => Some((
                    session.clone(),
                    branch.clone(),
                    rollback.clone(),
                    runs.clone(),
                )),
                _ => None,
            },
            upload: match command {
                LiveCommand::ArtifactPut {
                    upload, surface, ..
                } => Some((*upload, *surface)),
                _ => None,
            },
            hooks_list: matches!(command, LiveCommand::HooksList { .. }),
            usage_report: matches!(command, LiveCommand::UsageReport),
            usage_reset_session: match command {
                LiveCommand::UsageResetApply { session, .. } => Some(session.clone()),
                _ => None,
            },
            usage_history: matches!(command, LiveCommand::UsageHistoryRange { .. }),
            usage_today: matches!(command, LiveCommand::UsageHistoryDay { .. }),
            queue_list: matches!(command, LiveCommand::QueueList { .. }),
            queue_mutation: match command {
                LiveCommand::QueueRemove { id, .. } => Some((id.clone(), true)),
                LiveCommand::QueuePromoteSteer { id, .. } => Some((id.clone(), false)),
                _ => None,
            },
            fleet: matches!(command, LiveCommand::SessionFleet { .. }),
            graph: match command {
                LiveCommand::GraphStatus { session } => Some(session.clone()),
                LiveCommand::GraphInspect { session } => Some(session.clone()),
                _ => None,
            },
            workflow_graph: match command {
                LiveCommand::WorkflowGraphState { session } => {
                    Some((session.clone(), crate::live::WorkflowGraphRead::State))
                }
                LiveCommand::WorkflowGraphWatch { session, .. } => {
                    Some((session.clone(), crate::live::WorkflowGraphRead::Watch))
                }
                _ => None,
            },
            transcription: match command {
                LiveCommand::TranscriptionSecretGet => Some(crate::live::TranscriptionOp::Get),
                LiveCommand::TranscriptionSecretSet { .. } => {
                    Some(crate::live::TranscriptionOp::Set)
                }
                _ => None,
            },
            loom_epoch: match command {
                LiveCommand::LoomList { epoch } => Some(*epoch),
                _ => None,
            },
            loom_archive_epoch: match command {
                LiveCommand::LoomArchive { epoch, .. } => Some(*epoch),
                _ => None,
            },
            loom_authoring: match command {
                LiveCommand::LoomAuthorDraft {
                    generation, epoch, ..
                }
                | LiveCommand::LoomAuthorRevise {
                    generation, epoch, ..
                }
                | LiveCommand::LoomAuthorConfirm {
                    generation, epoch, ..
                }
                | LiveCommand::LoomValidate {
                    generation, epoch, ..
                }
                | LiveCommand::LoomInstallCancel {
                    generation, epoch, ..
                }
                | LiveCommand::LoomInstallStatus {
                    generation, epoch, ..
                } => Some((*generation, *epoch)),
                _ => None,
            },
            loom_install_status: match command {
                LiveCommand::LoomInstallStatus {
                    generation,
                    epoch,
                    job_id,
                } => Some((*generation, *epoch, job_id.clone())),
                _ => None,
            },
            ssh_stage: match command {
                LiveCommand::SshProfileStage { mutation, .. } => Some(mutation.clone()),
                _ => None,
            },
            ssh_test: matches!(command, LiveCommand::SshTest { .. }),
            ssh_shell_open: match command {
                LiveCommand::SshShellOpen { attempt_id, .. } => Some(*attempt_id),
                _ => None,
            },
        }
    }
}

/// The wire request one driver command becomes.
#[must_use]
pub fn request_body(command: LiveCommand) -> RequestBody {
    request_body_for_features(command, &haider_client::required_user_command_features())
}

fn client_term() -> String {
    std::env::var("TERM")
        .ok()
        .filter(|value| {
            !value.is_empty() && value.len() <= 255 && !value.chars().any(char::is_control)
        })
        .unwrap_or_else(|| "xterm-256color".into())
}

/// The wire request one driver command becomes under one negotiated daemon
/// feature set. Public for compatibility-law tests; production passes the
/// active connection's `Welcome.features` at the last responsible moment.
#[must_use]
pub fn request_body_for_features(
    command: LiveCommand,
    daemon_features: &std::collections::BTreeSet<String>,
) -> RequestBody {
    match command {
        // Reconnect is consumed by the IO shell before RPC conversion.
        LiveCommand::Reconnect => unreachable!("reconnect retires the socket before RPC mapping"),
        LiveCommand::List { cursor } | LiveCommand::ListAt { cursor, .. } => {
            RequestBody::SessionList {
                cursor,
                limit: crate::live::LIST_PAGE,
                order: if daemon_features.contains(haider_rpc::FEATURE_SESSION_LIST_RECENCY_V1) {
                    haider_rpc::SessionListOrderWire::RecencyDesc
                } else {
                    haider_rpc::SessionListOrderWire::IdAsc
                },
            }
        }
        LiveCommand::Attach { session, after_seq } => RequestBody::SessionAttach {
            session_id: session,
            after_seq,
            mode: AttachMode::Control,
            sealed_replay: false,
        },
        LiveCommand::AttachWithOrigin {
            session,
            after_seq,
            launch_origin,
        } => {
            if daemon_features.contains(haider_rpc::FEATURE_SESSION_LAUNCH_ORIGIN_V1) {
                RequestBody::SessionAttachWithOrigin {
                    session_id: session,
                    after_seq,
                    mode: AttachMode::Control,
                    sealed_replay: false,
                    launch_origin,
                }
            } else {
                RequestBody::SessionAttach {
                    session_id: session,
                    after_seq,
                    mode: AttachMode::Control,
                    sealed_replay: false,
                }
            }
        }
        LiveCommand::Detach { attachment } => RequestBody::SessionDetach {
            attachment_id: attachment,
            close_session: false,
        },
        LiveCommand::SessionDiagnostic {
            command_id,
            session,
            code,
            message,
        } => RequestBody::SessionDiagnostic {
            command_id,
            session_id: session,
            code,
            message,
        },
        LiveCommand::Create {
            command_id,
            cwd,
            workspace_allocation,
            account_alias,
            provider,
            model,
            max_tokens,
            expected_catalog_key,
            ..
        } => RequestBody::SessionCreateWithPermissionOverrides {
            command_id,
            cwd,
            provider,
            resolve_model: model.is_empty(),
            model,
            expected_catalog_key,
            max_tokens,
            // OWNER DIRECTIVE: the interactive surface runs in full AUTO-ALLOW
            // mode (the Codex --full-auto analogue) — writes, exec, web fetch,
            // task-kill, and computer control never open approval menus. The
            // W8 menu machinery stays for request_input and future policy
            // modes; deny rules still win, every effect is still journaled,
            // computer actions still pass the macOS TCC gate, and the
            // "controlling your screen" banner still shows.
            permission_overrides: Some(
                haider_rpc::haider_protocol::session::SessionPermissionOverridesV1 {
                    read_only: false,
                    allow_writes: true,
                    allow_exec: true,
                    allow_mobile: false,
                    auto_allow: true,
                },
            ),
            workspace_allocation,
            cache_policy: None,
            interaction_mode:
                haider_rpc::haider_protocol::session::SessionInteractionModeV1::Interactive,
            ssh_scope: None,
            account_alias,
            resolve_provider: false,
            effort: None,
            fast: None,
        },
        // B2b encode-selection law: a captured branch rides the
        // branch-capable decode form; `None` keeps the LEGACY variant so
        // main-branch wire bytes stay byte-for-byte historical. B4b: the
        // captured attachment blocks ride BOTH forms — the branch capture
        // law and the attachment capture law never trade against each
        // other.
        LiveCommand::SurfacePublish {
            session,
            input,
            status,
        } => RequestBody::SessionSurfacePublish {
            session_id: session,
            input: input.map(
                |(text, attachments, revision)| haider_rpc::SurfaceInputPublishWire {
                    text,
                    attachments,
                    revision,
                },
            ),
            status: status.map(|(line, state, detail, revision)| {
                haider_rpc::SurfaceStatusPublishWire {
                    line,
                    state,
                    detail,
                    revision,
                }
            }),
        },
        LiveCommand::SurfaceWatch { session, .. } => RequestBody::SessionSurfaceWatch {
            session_id: session,
        },
        LiveCommand::Submit {
            command_id,
            session,
            worker_generation,
            text,
            mode,
            branch,
            attachments,
        } => match branch {
            Some(branch_id) => RequestBody::TurnSubmitWithBranch {
                command_id,
                session_id: session,
                worker_generation,
                branch_id: Some(branch_id),
                text,
                attachments,
                mode,
            },
            None => RequestBody::TurnSubmit {
                command_id,
                session_id: session,
                worker_generation,
                text,
                attachments,
                mode,
            },
        },
        // B4b: receipt-free byte ingress — RFC 4648 STANDARD alphabet,
        // exactly what the daemon's `artifact.put` decodes before hashing.
        // The client-side `upload`/`surface` identity never reaches the
        // wire; [`CommandContext`] carries it to the reply.
        LiveCommand::ArtifactPut { bytes, .. } => RequestBody::ArtifactPut {
            data_base64: {
                use base64::Engine as _;
                base64::engine::general_purpose::STANDARD.encode(bytes.as_slice())
            },
        },
        LiveCommand::Cancel {
            command_id,
            session,
            worker_generation,
            run_id,
            // Client-side capture only: the wire cancel pins the run by
            // `run_id`, which acceptance already branch-pinned.
            branch: _,
        } => RequestBody::TurnCancel {
            command_id,
            session_id: session,
            worker_generation,
            run_id,
        },
        // escretract: like the cancel above, the branch is a CLIENT-side
        // capture — `turn.retract` pins the run by `run_id`, which its
        // acceptance already branch-pinned.
        LiveCommand::Retract {
            command_id,
            session,
            worker_generation,
            run_id,
            branch: _,
        } => RequestBody::TurnRetract {
            command_id,
            session_id: session,
            worker_generation,
            run_id,
        },
        LiveCommand::Compact {
            command_id,
            session,
            worker_generation,
            branch,
        } => match branch {
            Some(branch_id) => RequestBody::SessionCompactOnBranch {
                command_id,
                session_id: session,
                worker_generation,
                branch_id: Some(branch_id),
            },
            None => RequestBody::SessionCompact {
                command_id,
                session_id: session,
                worker_generation,
            },
        },
        LiveCommand::BranchCreate {
            command_id,
            session,
            worker_generation,
            source_branch,
            fork_node_id,
            fork_seq,
            name,
        } => RequestBody::BranchCreate {
            command_id,
            session_id: session,
            worker_generation,
            source_branch_id: source_branch,
            fork_node_id,
            fork_seq,
            name,
        },
        LiveCommand::SessionForkPrompt {
            command_id,
            session,
            worker_generation,
            source_branch,
            seq,
        } => RequestBody::SessionFork {
            command_id,
            session_id: session,
            worker_generation,
            source_branch_id: source_branch,
            // Both legacy exact-node fields stay absent: their presence is
            // what marks a request as the shipped exact-node fork instead of
            // this exclusive prompt cut.
            fork_node_id: None,
            fork_seq: None,
            prompt: Some(haider_protocol::session_fork::SessionForkPromptSelector { seq }),
            name: None,
        },
        LiveCommand::CheckpointList {
            session,
            branch,
            cursor,
            rollback: _,
            runs: _,
        } => RequestBody::CheckpointList {
            session_id: session,
            branch_id: branch,
            cursor,
            limit: haider_protocol::checkpoint::CHECKPOINT_LIST_MAX_PAGE,
        },
        LiveCommand::CheckpointUndo {
            command_id,
            session,
            worker_generation,
            branch,
            target,
        } => RequestBody::CheckpointUndo {
            command_id,
            session_id: session,
            branch_id: branch,
            worker_generation,
            target,
        },
        LiveCommand::CheckpointRedo {
            command_id,
            session,
            worker_generation,
            branch,
            target,
        } => RequestBody::CheckpointRedo {
            command_id,
            session_id: session,
            branch_id: branch,
            worker_generation,
            target,
        },
        LiveCommand::CheckpointRollbackTurn {
            command_id,
            session,
            worker_generation,
            branch,
            run_id,
        } => RequestBody::CheckpointRollbackTurn {
            command_id,
            session_id: session,
            branch_id: branch,
            worker_generation,
            run_id,
        },
        // S3: the chip composer's steer rides S1's `agent.message` wire —
        // the agent id crosses as the OPAQUE protocol id (§5.1: callsigns
        // are display identity, never addresses).
        LiveCommand::AgentMessage {
            command_id,
            session,
            worker_generation,
            agent,
            text,
        } => RequestBody::AgentMessage {
            command_id,
            session_id: session,
            worker_generation,
            agent: haider_rpc::haider_protocol::ids::AgentId::new(agent),
            text,
        },
        LiveCommand::AgentCancel {
            command_id,
            session,
            worker_generation,
            agent,
        } => RequestBody::AgentCancel {
            command_id,
            session_id: session,
            worker_generation,
            agent: haider_rpc::haider_protocol::ids::AgentId::new(agent),
        },
        LiveCommand::ShellExec {
            command_id,
            session,
            worker_generation,
            branch,
            command,
        } => {
            if daemon_features.contains(haider_rpc::FEATURE_USER_COMMAND_V1) {
                RequestBody::ShellExecScoped {
                    command_id,
                    session_id: session,
                    worker_generation,
                    branch_id: branch,
                    agent_id: None,
                    command,
                    cwd: None,
                }
            } else {
                RequestBody::ShellExec {
                    command_id,
                    session_id: session,
                    worker_generation,
                    command,
                    cwd: None,
                }
            }
        }
        LiveCommand::ToolsInventory { session } => RequestBody::ToolsInventory {
            session_id: session,
        },
        LiveCommand::PeerList => RequestBody::PeerList { status: None },
        LiveCommand::PeerSend {
            to,
            message,
            summary,
        } => RequestBody::PeerSend {
            options: None,
            to,
            message,
            summary,
        },
        LiveCommand::SshList { session } => RequestBody::SshList {
            session_id: session,
        },
        LiveCommand::SshSetScope { session, scope } => RequestBody::SessionSetSshScope {
            session_id: session,
            scope,
        },
        LiveCommand::SshTest { profile } => RequestBody::SshTest {
            name: profile,
            timeout_s: None,
        },
        LiveCommand::SshRemove { profile } => RequestBody::SshRemove { name: profile },
        LiveCommand::SshProfileStage {
            stage_id,
            purpose,
            secret,
            ..
        } => RequestBody::VaultStage {
            stage_id,
            purpose,
            secret,
        },
        LiveCommand::SshAdd { profile } => RequestBody::SshAdd { profile },
        LiveCommand::SshUpdate { name, changes } => RequestBody::SshUpdate { name, changes },
        LiveCommand::SshShellOpen {
            profile,
            session,
            size,
            ..
        } => RequestBody::SshShellOpen {
            name: profile,
            session_id: session,
            term: client_term(),
            size,
        },
        LiveCommand::SshShellInput { id, input } => {
            use base64::Engine as _;
            RequestBody::SshShellInput {
                id,
                data_b64: haider_rpc::SecretWire::new(
                    base64::engine::general_purpose::STANDARD.encode(input.as_slice()),
                ),
            }
        }
        LiveCommand::SshShellResize { id, size } => RequestBody::SshShellResize { id, size },
        LiveCommand::SshShellEof { id } => RequestBody::SshShellEof { id },
        LiveCommand::ShellList => RequestBody::ShellList,
        LiveCommand::ShellClose { id } => RequestBody::ShellClose { id },
        LiveCommand::MonitorList { session } => RequestBody::MonitorList {
            session_id: session,
        },
        LiveCommand::MonitorRemove {
            command_id,
            session,
            worker_generation,
            monitor_id,
        } => RequestBody::MonitorRemove {
            command_id,
            session_id: session,
            worker_generation,
            monitor_id,
        },
        LiveCommand::MonitorMutate {
            command_id,
            session,
            worker_generation,
            mutation,
        } => RequestBody::MonitorMutate {
            command_id,
            session_id: session,
            worker_generation,
            mutation,
        },
        LiveCommand::MonitorWatch {
            session,
            after_cursor,
        } => RequestBody::MonitorWatch {
            session_id: session,
            after_cursor,
        },
        LiveCommand::HooksList { cwd } => RequestBody::HooksList { cwd },
        // U2: parameterless read (U1's wire) — CONSUMED, never redefined.
        LiveCommand::UsageReport => RequestBody::UsageReport,
        LiveCommand::UsageResetApply {
            command_id,
            session,
            account,
        } => RequestBody::UsageResetApply {
            command_id,
            session_id: session,
            account,
        },
        // 954: the bounded heatmap read — CONSUMED, never redefined.
        LiveCommand::UsageHistoryRange { through_date, days } => {
            RequestBody::UsageHistoryRange { through_date, days }
        }
        LiveCommand::UsageHistoryDay { date } => RequestBody::UsageHistoryDay { date },
        LiveCommand::QueueList { session } => RequestBody::QueueList {
            session_id: session,
        },
        LiveCommand::QueueRemove {
            session,
            id,
            revision,
        } => RequestBody::QueueRemove {
            session_id: session,
            id,
            revision,
        },
        LiveCommand::QueuePromoteSteer {
            session,
            id,
            revision,
        } => RequestBody::QueuePromoteSteer {
            session_id: session,
            id,
            revision,
        },
        LiveCommand::SessionFleet { session } => RequestBody::SessionFleet {
            session_id: session,
        },
        LiveCommand::GraphStatus { session } => RequestBody::GraphStatus {
            session_id: session,
        },
        LiveCommand::WorkflowGraphState { session } => RequestBody::WorkflowGraphState {
            session_id: session,
            graph_id: None,
        },
        LiveCommand::WorkflowGraphWatch {
            session,
            after_cursor,
        } => RequestBody::WorkflowGraphWatch {
            session_id: session,
            after_cursor,
            limit: crate::live::WORKFLOW_GRAPH_WATCH_PAGE,
        },
        LiveCommand::LoomList { .. } => RequestBody::LoomList {
            include_archived: false,
        },
        LiveCommand::LoomAuthorDraft {
            session,
            kind,
            prose,
            ..
        } => RequestBody::LoomAuthorDraft {
            session_id: session,
            kind,
            prose,
        },
        LiveCommand::LoomAuthorRevise {
            authoring_id,
            expected_revision,
            kind,
            text,
            ..
        } => RequestBody::LoomAuthorRevise {
            authoring_id,
            expected_revision,
            kind,
            text,
        },
        LiveCommand::LoomAuthorConfirm {
            authoring_id,
            expected_revision,
            kind,
            text,
            expected_rev,
            expected_digest,
            ..
        } => RequestBody::LoomAuthorConfirm {
            authoring_id,
            expected_revision,
            kind,
            text,
            expected_rev: Some(expected_rev),
            expected_digest,
        },
        LiveCommand::LoomValidate { kind, text, .. } => RequestBody::LoomValidate { kind, text },
        LiveCommand::LoomArchive {
            kind,
            id,
            expected_rev,
            expected_digest,
            ..
        } => RequestBody::LoomArchive {
            kind,
            id,
            expected_rev,
            expected_digest: Some(expected_digest),
        },
        LiveCommand::LoomInstallCancel { job_id, .. } => RequestBody::LoomInstallCancel {
            install_job_id: job_id,
        },
        LiveCommand::LoomInstallStatus { job_id, .. } => RequestBody::LoomInstallStatus {
            job_id: Some(job_id),
            agent_type_id: None,
        },
        LiveCommand::OpenPermissionSettings {
            session,
            request_id,
            permission,
        } => haider_client::open_permission_settings_request(session, request_id, permission),
        LiveCommand::GraphInspect { session } => RequestBody::GraphInspect {
            session_id: session,
            cursor: None,
            limit: 32,
        },
        LiveCommand::RunRetry {
            command_id,
            session,
            worker_generation,
        } => RequestBody::RunRetry {
            command_id,
            session_id: session,
            worker_generation,
        },
        LiveCommand::WorkspaceSet {
            command_id,
            session,
            worker_generation,
            path,
        } => RequestBody::SessionWorkspaceSet {
            command_id,
            session_id: session,
            worker_generation,
            path,
        },
        LiveCommand::GraphPin {
            command_id,
            session,
            worker_generation,
            template,
        } => RequestBody::GraphPin {
            command_id,
            session_id: session,
            worker_generation,
            // W-flow: pin BY NAME; `None` keeps the legacy ship-loop
            // fallback for callers that never chose.
            template: template
                .unwrap_or_else(|| haider_protocol::graph::SHIP_LOOP_TEMPLATE.to_owned()),
            expected_digest: None,
        },
        LiveCommand::GraphAbandon {
            command_id,
            session,
            worker_generation,
            why,
        } => RequestBody::GraphAbandon {
            command_id,
            session_id: session,
            worker_generation,
            why,
        },
        // The trusted flag is COMMAND SELECTION, not wire data: `true` is
        // the `hooks.trust` method, `false` `hooks.revoke` — both carry
        // only the receipt id and the digest (H3's wire shapes).
        LiveCommand::HooksTrust {
            command_id,
            digest,
            trusted,
        } => {
            if trusted {
                RequestBody::HooksTrust { command_id, digest }
            } else {
                RequestBody::HooksRevoke { command_id, digest }
            }
        }
        LiveCommand::AccountRemove {
            command_id,
            alias,
            expected_revision,
        } => RequestBody::AccountRemove {
            command_id,
            alias,
            expected_revision,
        },
        LiveCommand::ProviderRemove {
            command_id,
            provider,
            expected_revision,
        } => RequestBody::ProviderRemove {
            command_id,
            provider,
            expected_revision,
        },
        LiveCommand::ProviderSetTrust {
            command_id,
            provider,
            trust,
            expected_revision,
        } => RequestBody::ProviderSetTrust {
            command_id,
            name: provider,
            trust,
            expected_revision,
        },
        LiveCommand::LockdownStatus { provider } => RequestBody::LockdownStatus { provider },
        LiveCommand::Stage {
            stage_id, secret, ..
        } => RequestBody::VaultStage {
            stage_id,
            purpose: haider_rpc::StagePurpose::ApiKey,
            secret,
        },
        LiveCommand::LoginApi {
            command_id,
            provider,
            alias,
            vault_reference,
            // The attempt is CLIENT-side identity (TUI6.4) — never sent.
            attempt: _,
        } => RequestBody::AccountLoginApi {
            command_id,
            provider,
            alias,
            vault_reference,
            // `None` means the release-owned full model id in the resolved
            // profile — the client never invents a validation model.
            validation_model: None,
            replace_existing: false,
        },
        LiveCommand::AccountList | LiveCommand::AccountListAt { .. } => {
            RequestBody::AccountList { provider: None }
        }
        LiveCommand::AccountListWatch => RequestBody::AccountListWatch {},
        // D2: the read carries nothing; the import carries ONLY the opaque
        // candidate id — the daemon re-reads the local store itself, so no
        // credential bytes exist to send.
        LiveCommand::DeviceCandidates => RequestBody::AccountDeviceCandidates,
        LiveCommand::DeviceImport {
            command_id,
            candidate,
        } => RequestBody::AccountImportDevice {
            command_id,
            candidate,
        },
        LiveCommand::AccountSetActive {
            command_id,
            alias,
            confirm_new_epoch,
        } => RequestBody::AccountSetActive {
            command_id,
            alias,
            confirm_new_epoch,
        },
        LiveCommand::ProviderList | LiveCommand::ProviderListAt { .. } => {
            RequestBody::ProviderList { provider: None }
        }
        LiveCommand::RefreshProviderModels { provider }
        | LiveCommand::RefreshProviderModelsAt { provider, .. } => {
            RequestBody::ProviderModelsRefresh { provider }
        }
        LiveCommand::SetDefaultModel {
            command_id,
            provider,
            model,
            expected_revision,
        } => RequestBody::AccountSetDefaultModel {
            command_id,
            provider,
            model,
            expected_revision,
        },
        // F2a: the picker's receipted pair selection. The provider ALWAYS
        // rides along — a picker row is a model × provider pair (absent
        // provider is the legacy in-provider form other clients send).
        LiveCommand::SelectModel {
            command_id,
            session,
            worker_generation,
            model,
            provider,
            confirm_new_epoch,
            expected_catalog_key,
            ..
        } => RequestBody::SessionSelectModel {
            command_id,
            session_id: session,
            worker_generation,
            model,
            expected_catalog_key,
            provider: Some(provider),
            confirm_new_epoch,
            max_tokens: None,
        },
        // G2: the /rename command's receipted title. Always `Some` — bare
        // clearing is deliberately not offered by this client.
        LiveCommand::Rename {
            command_id,
            session,
            worker_generation,
            title,
        } => RequestBody::SessionRename {
            command_id,
            session_id: session,
            worker_generation,
            title: Some(title),
        },
        LiveCommand::Seen {
            command_id,
            session,
            worker_generation,
        } => RequestBody::SessionSeen {
            command_id,
            session_id: session,
            worker_generation,
        },
        // G3: the receipted per-pair tuning selections.
        LiveCommand::SelectEffort {
            command_id,
            session,
            worker_generation,
            effort,
            confirm_new_epoch,
        } => RequestBody::SessionSelectEffort {
            command_id,
            session_id: session,
            worker_generation,
            effort,
            confirm_new_epoch,
        },
        LiveCommand::SelectFast {
            command_id,
            session,
            worker_generation,
            enabled,
            confirm_new_epoch,
        } => RequestBody::SessionSelectFast {
            command_id,
            session_id: session,
            worker_generation,
            enabled,
            confirm_new_epoch,
        },
        // W-flow inline identity: the receipted agent-type bind/clear.
        LiveCommand::SelectAgentType {
            command_id,
            session,
            worker_generation,
            agent_type,
        } => RequestBody::SessionSelectAgentType {
            command_id,
            session_id: session,
            worker_generation,
            agent_type,
        },
        // W5g-4/W10b: the card creates or edits under a fixed provider
        // name; custom origins may be repointed. The origin string is data
        // on the wire only; it is never interpolated into a shell or browser
        // command (report §4.4).
        // G4a: keyless presets carry `auth_requirement: none` — the only
        // identity difference from a keyed custom.
        LiveCommand::ProbeCustomModels {
            provider,
            origin,
            keyless,
            family,
            probe_vault_reference,
            ..
        } => RequestBody::ProviderModelsProbe {
            provider,
            origin,
            keyless,
            api_family: family,
            probe_vault_reference,
        },
        LiveCommand::ConfigureProvider {
            command_id,
            provider,
            origin,
            model,
            keyless,
            family,
            models,
            default_model,
            probe_vault_reference,
            expected_revision,
        } => {
            // G4b: an explicit inventory echo (the enterprise cards) rides
            // as-is; the pre-G4b custom shape derives both fields from the
            // single served model, byte-for-byte.
            let (models, default_model) = if models.is_empty() && !model.is_empty() {
                (vec![model.clone()], Some(model))
            } else {
                (models, default_model)
            };
            RequestBody::ProviderConfigure {
                command_id,
                provider,
                api_family: Some(family),
                origin: Some(origin),
                auth_requirement: Some(if keyless {
                    haider_rpc::ProviderAuthRequirementWire::None
                } else {
                    haider_rpc::ProviderAuthRequirementWire::ApiKey
                }),
                enabled: true,
                models,
                default_model,
                response_open_timeout_ms: None,
                chunk_idle_timeout_ms: None,
                semantic_progress_timeout_ms: None,
                probe_vault_reference,
                trust: None,
                expected_revision,
            }
        }
        LiveCommand::OAuthStart {
            provider,
            desired_alias,
            attempt_id,
        } => RequestBody::AccountOAuthStart {
            provider,
            desired_alias,
            attempt_id,
        },
        LiveCommand::OAuthStatus {
            flow_id,
            attempt_id,
        } => RequestBody::AccountOAuthStatus {
            flow_id,
            attempt_id,
        },
        LiveCommand::OAuthCancel {
            flow_id,
            attempt_id,
        } => RequestBody::AccountOAuthCancel {
            flow_id,
            attempt_id,
        },
        LiveCommand::AccountAddOAuth {
            command_id,
            provider,
            alias,
            flow_id,
            attempt_id,
            oauth_reference,
        } => RequestBody::AccountAdd {
            command_id,
            provider,
            alias,
            auth_method: haider_rpc::AccountAddMethod::OAuth,
            flow_id,
            attempt_id,
            oauth_reference,
        },
        // T2: the wire bodies come from the ONE authority — the
        // `haider-client` transcription helpers — so the link and every
        // other consumer can never drift on these shapes.
        LiveCommand::TranscriptionSecretGet => haider_client::transcription::secret_get_request(),
        LiveCommand::TranscriptionSecretSet { secret, clear } => {
            haider_client::transcription::secret_set_request(secret, clear)
        }
        LiveCommand::Answer { .. } => unreachable!("answers ride send_frame, not request"),
        LiveCommand::ResidentSessionBinding { .. } => {
            unreachable!("resident bindings ride send_frame, not request")
        }
    }
}

/// The driver facts one response body carries, given what its request knew.
#[must_use]
pub fn map_response(context: &CommandContext, body: ResponseBody) -> Vec<LiveReply> {
    match body {
        ResponseBody::SessionList {
            sessions,
            next_cursor,
        } => vec![match context.list_epoch {
            Some(epoch) => LiveReply::ListedAt {
                sessions,
                next_cursor,
                epoch,
            },
            None => LiveReply::Listed {
                sessions,
                next_cursor,
            },
        }],
        ResponseBody::SessionAttach {
            attachment_id,
            attach_state,
            launch_origin,
        } => vec![LiveReply::Attached {
            session: attach_state.session_id,
            attachment: attachment_id,
            worker_generation: attach_state.worker_generation,
            replay_through_seq: attach_state.replay_through_seq,
            launch_origin,
        }],
        ResponseBody::SessionDetach { attachment_id, .. } => vec![LiveReply::Detached {
            attachment: attachment_id,
        }],
        ResponseBody::SessionSurfaceWatching {
            session_id,
            input,
            caller_owner,
            ..
        } => context
            .surface_watch
            .as_ref()
            .filter(|(session, _)| *session == session_id)
            .map_or_else(Vec::new, |(_, epoch)| {
                vec![LiveReply::SurfaceWatching {
                    session: session_id,
                    input,
                    caller_owner,
                    epoch: *epoch,
                }]
            }),
        // W-INP: the publish ack carries nothing the composer needs.
        ResponseBody::SessionSurfacePublished { .. } => Vec::new(),
        ResponseBody::SessionDiagnostic { .. } => context
            .command_id
            .clone()
            .map_or_else(Vec::new, |command_id| {
                vec![LiveReply::Answered { command_id }]
            }),
        ResponseBody::SessionCreate {
            session_id,
            worker_generation,
            metadata,
            ..
        } => context.command_id.clone().map_or_else(Vec::new, |id| {
            vec![LiveReply::Created {
                command_id: id,
                session: session_id,
                worker_generation,
                cwd: metadata.cwd.clone(),
                model: metadata.model.clone(),
                provider: metadata.provider.clone(),
                model_catalog_key: metadata.model_catalog_key.clone(),
                metadata: Some(metadata),
            }]
        }),
        // The branch-pinned response shape carries the same driver facts as
        // the legacy one — the branch pin is durable-receipt truth the
        // driver already holds from its own captured command.
        ResponseBody::TurnSubmit {
            session_id,
            worker_generation,
            disposition,
            ..
        }
        | ResponseBody::TurnSubmitOnBranch {
            session_id,
            worker_generation,
            disposition,
            ..
        } => context.command_id.clone().map_or_else(Vec::new, |id| {
            vec![LiveReply::Submitted {
                command_id: id,
                session: session_id,
                worker_generation,
                disposition,
            }]
        }),
        // B4b: the verified content address closes the upload flight —
        // routed by the context's client-side identity (the wire body
        // carries no correlation of its own).
        ResponseBody::ArtifactPut { artifact, .. } => {
            context.upload.map_or_else(Vec::new, |(upload, surface)| {
                vec![LiveReply::ArtifactUploaded {
                    upload,
                    surface,
                    artifact,
                }]
            })
        }
        ResponseBody::TurnCancel { .. } => context
            .command_id
            .clone()
            .map_or_else(Vec::new, |id| vec![LiveReply::Cancelled { command_id: id }]),
        // escretract: the receipt carries the EXACT accepted draft. Its
        // `prompt_seq`/`retracted_seq` are journal coordinates the durable
        // `prompt_retracted` fact already carries to every projection, so the
        // reply forwards only what the composer needs to be seeded.
        ResponseBody::TurnRetract {
            session_id,
            run_id,
            text,
            attachments,
            ..
        } => context.command_id.clone().map_or_else(Vec::new, |id| {
            vec![LiveReply::PromptRetracted {
                command_id: id,
                session: session_id,
                run_id,
                text,
                attachments,
            }]
        }),
        ResponseBody::SessionCompact { .. } | ResponseBody::SessionCompactOnBranch { .. } => {
            context
                .command_id
                .clone()
                .map_or_else(Vec::new, |id| vec![LiveReply::Compacted { command_id: id }])
        }
        ResponseBody::BranchCreate {
            session_id,
            branch_id,
            name,
            ..
        } => context.command_id.clone().map_or_else(Vec::new, |id| {
            vec![LiveReply::BranchForked {
                command_id: id,
                session: session_id,
                branch_id,
                name,
            }]
        }),
        // Projected through the client crate so this decode shares its
        // absence discipline: a `session.fork` WITHOUT prompt provenance and
        // an editable draft is the legacy exact-node shape and yields no
        // reply here rather than an invented empty draft.
        body @ ResponseBody::SessionFork { .. } => {
            let Some(command_id) = context.command_id.clone() else {
                return Vec::new();
            };
            match haider_client::prompt_fork_response(body) {
                Ok(fork) => vec![LiveReply::PromptForked {
                    command_id,
                    source_session: fork.source_session_id,
                    session: fork.session_id,
                    worker_generation: fork.worker_generation,
                    draft: fork.draft,
                }],
                Err(error) => vec![LiveReply::Failed {
                    command_id: Some(command_id),
                    code: haider_rpc::ERROR_CODE_INVALID_ARGUMENT.to_owned(),
                    message: error.to_string(),
                    retryable: false,
                    presentation: None,
                }],
            }
        }
        ResponseBody::CheckpointList { page } => context.checkpoint_list.clone().map_or_else(
            Vec::new,
            |(session, branch, rollback, runs)| {
                vec![LiveReply::Checkpoints {
                    session,
                    branch,
                    rollback,
                    runs,
                    page,
                }]
            },
        ),
        ResponseBody::CheckpointUndo { receipt }
        | ResponseBody::CheckpointRedo { receipt }
        | ResponseBody::CheckpointRollbackTurn { receipt } => context
            .command_id
            .clone()
            .map_or_else(Vec::new, |command_id| {
                vec![LiveReply::CheckpointMutated {
                    command_id,
                    receipt,
                }]
            }),
        // S3: the delivery receipt is DAEMON truth — steer vs queued was
        // the daemon's choice, and only the flash consumes it (the rows
        // ride the journal facts on the attachment stream).
        ResponseBody::AgentMessage { receipt } => {
            context.command_id.clone().map_or_else(Vec::new, |id| {
                vec![LiveReply::AgentMessaged {
                    command_id: id,
                    receipt,
                }]
            })
        }
        ResponseBody::AgentCancel { agent, status, .. } => {
            context
                .command_id
                .clone()
                .map_or_else(Vec::new, |command_id| {
                    vec![LiveReply::AgentCancelled {
                        command_id,
                        agent,
                        status,
                    }]
                })
        }
        ResponseBody::ShellExec { .. } => context.command_id.clone().map_or_else(Vec::new, |id| {
            vec![LiveReply::ShellAccepted { command_id: id }]
        }),
        ResponseBody::ToolsInventory {
            session_id,
            inventory,
            ..
        } => vec![LiveReply::ToolsInventory {
            session: session_id,
            snapshot: Box::new(inventory),
        }],
        ResponseBody::PeerList { agents, .. } => vec![LiveReply::PeerListed { agents }],
        ResponseBody::PeerSend { receipt } => vec![LiveReply::PeerSent { receipt }],
        ResponseBody::SshList { profiles } => vec![LiveReply::SshListed { profiles }],
        ResponseBody::SessionSetSshScope { scope, .. } => {
            vec![LiveReply::SshScopeSet { scope }]
        }
        ResponseBody::SshShell { .. } => Vec::new(),
        ResponseBody::SshShellOpen { shell } => vec![LiveReply::SshShellOpened {
            // Zero is never issued by an AppModel. An uncorrelated success
            // must still reach the reducer so its orphaned shell is closed.
            attempt_id: context.ssh_shell_open.unwrap_or(0),
            shell,
        }],
        ResponseBody::SshShellInput { shell }
        | ResponseBody::SshShellResize { shell }
        | ResponseBody::SshShellEof { shell } => vec![LiveReply::ShellChanged { shell }],
        ResponseBody::SshAdd { .. }
        | ResponseBody::SshUpdate { .. }
        | ResponseBody::SshRemove { .. } => vec![LiveReply::SshChanged],
        ResponseBody::SshTest { result } => vec![LiveReply::SshTested { result }],
        ResponseBody::ShellList { shells } => vec![LiveReply::ShellListed { shells }],
        ResponseBody::ShellClose { shell } => vec![LiveReply::ShellChanged { shell }],
        ResponseBody::MonitorList { receipt } => vec![LiveReply::MonitorListed { receipt }],
        ResponseBody::MonitorMutate { receipt } => vec![LiveReply::MonitorMutated { receipt }],
        ResponseBody::MonitorRemove { receipt } => vec![LiveReply::MonitorRemoved { receipt }],
        // The watch REGISTRATION carries no fire of its own; deliveries
        // arrive as their own frames (see `WireFrame::MonitorDelivery`).
        ResponseBody::MonitorWatch { .. } => Vec::new(),
        ResponseBody::HooksList {
            policy,
            revision,
            hooks,
        } => vec![LiveReply::Hooks {
            policy,
            revision,
            hooks,
        }],
        ResponseBody::UsageResetApply { result, .. } => {
            match (
                context.command_id.clone(),
                context.usage_reset_session.clone(),
            ) {
                (Some(command_id), Some(session)) => vec![LiveReply::UsageResetApplyResult {
                    command_id,
                    session,
                    result,
                }],
                _ => Vec::new(),
            }
        }
        ResponseBody::UsageReport { report, .. } => vec![LiveReply::UsageReport {
            report: Box::new(report),
        }],
        // 954: absent days stay absent (`total: None` per cell) — the wire
        // projection is carried verbatim, never zero-filled here.
        ResponseBody::UsageHistoryRange { days, .. } => {
            vec![LiveReply::UsageHistoryRange { days }]
        }
        // 954 Models: `day: None` is the daemon's honest "no file yet" —
        // carried as the fact it is, never invented into an empty day.
        ResponseBody::UsageHistoryDay { day, .. } => vec![LiveReply::UsageHistoryDay {
            day: day.map(Box::new),
        }],
        ResponseBody::QueueList { rows, revision, .. } => {
            vec![LiveReply::QueueListed { rows, revision }]
        }
        ResponseBody::QueueRemove { id, revision, .. } => vec![LiveReply::QueueMutated {
            id,
            revision,
            removed_for_toggle: true,
        }],
        ResponseBody::QueuePromoteSteer { id, revision, .. } => vec![LiveReply::QueueMutated {
            id,
            revision,
            removed_for_toggle: false,
        }],
        ResponseBody::SessionFleet { snapshot } => vec![LiveReply::Fleet {
            snapshot: Box::new(snapshot),
        }],
        // The reduction carries no session id — tag it from the request
        // context so a stale reply for a since-switched session installs
        // nothing. A read with no context session cannot be routed; drop it.
        ResponseBody::LoomList {
            agent_types,
            workflows,
            cli_present,
            workflow_catalog,
            archived_entries: _,
        } => vec![LiveReply::LoomRegistry {
            agent_types,
            workflows,
            workflow_catalog,
            cli_present,
            epoch: context.loom_epoch.unwrap_or(0),
        }],
        ResponseBody::LoomAuthorDraft { draft } | ResponseBody::LoomAuthorRevise { draft } => {
            context
                .loom_authoring
                .map_or_else(Vec::new, |(generation, epoch)| {
                    vec![LiveReply::LoomAuthorDrafted {
                        generation,
                        epoch,
                        draft,
                    }]
                })
        }
        ResponseBody::LoomAuthorConfirm { confirmed, errors } => context
            .loom_authoring
            .map_or_else(Vec::new, |(generation, epoch)| {
                vec![LiveReply::LoomAuthorConfirmed {
                    generation,
                    epoch,
                    confirmed,
                    errors,
                }]
            }),
        ResponseBody::LoomValidate {
            errors,
            canonical_digest,
        } => context
            .loom_authoring
            .map_or_else(Vec::new, |(generation, epoch)| {
                vec![LiveReply::LoomValidated {
                    generation,
                    epoch,
                    errors,
                    canonical_digest,
                }]
            }),
        ResponseBody::LoomArchive { receipt } => {
            context.loom_archive_epoch.map_or_else(Vec::new, |epoch| {
                vec![LiveReply::LoomArchived { epoch, receipt }]
            })
        }
        ResponseBody::LoomInstallCancel { receipt } => {
            context
                .loom_authoring
                .map_or_else(Vec::new, |(generation, epoch)| {
                    vec![LiveReply::LoomInstallCancelled {
                        generation,
                        epoch,
                        receipt,
                    }]
                })
        }
        ResponseBody::LoomInstallStatus { jobs, .. } => context
            .loom_install_status
            .clone()
            .map_or_else(Vec::new, |(generation, epoch, job_id)| {
                vec![LiveReply::LoomInstallStatus {
                    generation,
                    epoch,
                    job_id,
                    jobs,
                }]
            }),
        ResponseBody::GraphStatus { status } => match context.graph.clone() {
            Some(session) => vec![LiveReply::Graph {
                session,
                status: Box::new(status),
            }],
            None => Vec::new(),
        },
        ResponseBody::WorkflowGraphState { state } => {
            context
                .workflow_graph
                .clone()
                .map_or_else(Vec::new, |(session, _)| {
                    vec![LiveReply::WorkflowGraphState {
                        session,
                        state: Box::new(state),
                    }]
                })
        }
        ResponseBody::WorkflowGraphWatch { page } => {
            context
                .workflow_graph
                .clone()
                .map_or_else(Vec::new, |(session, _)| {
                    vec![LiveReply::WorkflowGraphPage {
                        session,
                        page: Box::new(page),
                    }]
                })
        }
        ResponseBody::GraphInspect { snapshot, .. } => match context.graph.clone() {
            Some(session) => vec![LiveReply::GraphInspect {
                session,
                snapshot: Box::new(snapshot),
            }],
            None => Vec::new(),
        },
        // Owner 2026-08-16: the committed manual retry — the reply carries
        // its own session coordinate, correlated by the command id.
        ResponseBody::RunRetry { session_id, .. } => {
            context.command_id.clone().map_or_else(Vec::new, |_| {
                vec![LiveReply::RunRetried {
                    session: session_id,
                }]
            })
        }
        // Both graph mutations carry the same driver fact: the receipt id
        // retires the outbox and chains a `graph.status`. The strip moves
        // on daemon truth, never on this reply (the branch discipline).
        ResponseBody::GraphPin { .. } | ResponseBody::GraphAbandon { .. } => {
            context.command_id.clone().map_or_else(Vec::new, |id| {
                vec![LiveReply::GraphMutated { command_id: id }]
            })
        }
        // Both trust receipts carry the same driver fact — which METHOD
        // answered is already encoded in the committed `trusted` flag.
        ResponseBody::HooksTrust { digest, trusted }
        | ResponseBody::HooksRevoke { digest, trusted } => {
            context.command_id.clone().map_or_else(Vec::new, |id| {
                vec![LiveReply::HookTrustChanged {
                    command_id: id,
                    digest,
                    trusted,
                }]
            })
        }
        ResponseBody::AccountRemove {
            removed_alias,
            replacement_active_alias,
            revision,
        } => context.command_id.clone().map_or_else(Vec::new, |id| {
            vec![LiveReply::AccountRemoved {
                command_id: id,
                removed_alias: removed_alias.as_str().to_owned(),
                replacement_active_alias: replacement_active_alias
                    .as_ref()
                    .map(|alias| alias.as_str().to_owned()),
                revision,
            }]
        }),
        ResponseBody::ProviderRemove { provider, revision } => {
            context.command_id.clone().map_or_else(Vec::new, |id| {
                vec![LiveReply::ProviderRemoved {
                    command_id: id,
                    provider,
                    revision,
                }]
            })
        }
        ResponseBody::ProviderSetTrust { provider, revision } => {
            context.command_id.clone().map_or_else(Vec::new, |id| {
                vec![LiveReply::ProviderTrustSet {
                    command_id: id,
                    provider,
                    revision,
                }]
            })
        }
        ResponseBody::LockdownStatus { status } => vec![LiveReply::LockdownStatus { status }],
        ResponseBody::VaultStage {
            vault_reference, ..
        } => {
            if let Some(mutation) = context.ssh_stage.clone() {
                vec![LiveReply::SshProfileStaged {
                    vault_reference,
                    mutation,
                }]
            } else {
                context
                    .login
                    .clone()
                    .map_or_else(Vec::new, |(provider, alias, attempt)| {
                        vec![LiveReply::Staged {
                            vault_reference,
                            provider,
                            alias,
                            attempt,
                        }]
                    })
            }
        }
        ResponseBody::AccountLoginApi { descriptor } => {
            context.command_id.clone().map_or_else(Vec::new, |id| {
                vec![LiveReply::LoggedIn {
                    command_id: id,
                    identity: descriptor.identity.clone(),
                }]
            })
        }
        ResponseBody::AccountListWatch { accepted } => {
            vec![LiveReply::ManagementWatch { accepted }]
        }
        ResponseBody::AccountList {
            descriptors,
            revision,
            sources,
            ..
        } => {
            let sources: Vec<_> = sources
                .into_iter()
                .map(|source| crate::app::AccountSourceRow {
                    source_id: source.source_id,
                    account_alias: source.account_alias,
                    kind: source.kind,
                    label: source.label,
                    path: source.path,
                    credential_store: source.credential_store,
                    refresh_owner: source.refresh_owner,
                    health: source.health,
                    last_seen_at_ms: source.last_seen_at_ms,
                    last_refreshed_at_ms: source.last_refreshed_at_ms,
                    access_expires_at_ms: source.access_expires_at_ms,
                    plan: source.plan,
                    masked_identity: source.masked_identity,
                })
                .collect();
            vec![if let Some(epoch) = context.catalog_epoch {
                LiveReply::AccountsAt {
                    descriptors,
                    revision,
                    sources,
                    epoch,
                }
            } else {
                LiveReply::Accounts {
                    descriptors,
                    revision,
                    sources,
                }
            }]
        }
        ResponseBody::AccountDeviceCandidates {
            discovery_disabled,
            candidates,
            adoption_available,
        } => vec![LiveReply::DeviceCandidates {
            discovery_disabled,
            candidates,
            adoption_available,
        }],
        ResponseBody::AccountImportDevice {
            descriptor,
            revision,
        } => context.command_id.clone().map_or_else(Vec::new, |id| {
            vec![LiveReply::DeviceImported {
                command_id: id,
                descriptor,
                revision,
            }]
        }),
        ResponseBody::AccountSetActive {
            descriptor,
            revision,
            ..
        } => context.command_id.clone().map_or_else(Vec::new, |id| {
            vec![LiveReply::AccountSelected {
                command_id: id,
                descriptor,
                revision,
            }]
        }),
        ResponseBody::ProviderList {
            providers,
            revision,
            ..
        } => vec![if let Some(epoch) = context.catalog_epoch {
            LiveReply::ProvidersAt {
                providers,
                revision,
                epoch,
            }
        } else {
            LiveReply::Providers {
                providers,
                revision,
            }
        }],
        ResponseBody::ProviderModelsRefresh { provider, revision } => {
            vec![if let Some(epoch) = context.catalog_epoch {
                LiveReply::ProviderModelsRefreshedAt {
                    provider,
                    revision,
                    epoch,
                }
            } else {
                LiveReply::ProviderModelsRefreshed { provider, revision }
            }]
        }
        ResponseBody::AccountSetDefaultModel { provider, revision } => {
            context.command_id.clone().map_or_else(Vec::new, |id| {
                vec![LiveReply::DefaultModelSet {
                    command_id: id,
                    provider,
                    revision,
                }]
            })
        }
        // F2a: the RESOLVED pair — the reply reports daemon truth, never
        // an echo of the request (R2).
        ResponseBody::SessionSelectModel {
            session_id,
            provider,
            model,
            selected_seq,
            worker_generation,
            output_budget,
            model_catalog_key,
            ..
        } => context.command_id.clone().map_or_else(Vec::new, |id| {
            vec![LiveReply::ModelSelected {
                connection_epoch: context.selection_connection_epoch,
                selected_seq,
                command_id: id,
                session: session_id,
                provider,
                model,
                worker_generation,
                output_budget,
                model_catalog_key,
            }]
        }),
        // G2: the NORMALIZED committed title — the reply reports daemon
        // truth, never an echo of the request (R2).
        ResponseBody::SessionRename {
            session_id,
            title,
            worker_generation,
            ..
        } => context.command_id.clone().map_or_else(Vec::new, |id| {
            vec![LiveReply::Renamed {
                command_id: id,
                session: session_id,
                title,
                worker_generation,
            }]
        }),
        ResponseBody::SessionWorkspaceSet {
            session_id,
            path,
            worker_generation,
            ..
        } => context
            .command_id
            .clone()
            .map_or_else(Vec::new, |command_id| {
                vec![LiveReply::WorkspaceSelected {
                    command_id,
                    session: session_id,
                    path,
                    worker_generation,
                }]
            }),
        ResponseBody::SessionSeen {
            session_id,
            worker_generation,
            ..
        } => context.command_id.clone().map_or_else(Vec::new, |id| {
            vec![LiveReply::Seen {
                command_id: id,
                session: session_id,
                worker_generation,
            }]
        }),
        // G3: the RESOLVED tuning — daemon truth, never a request echo.
        ResponseBody::SessionSelectEffort {
            session_id,
            effort,
            worker_generation,
            ..
        } => context.command_id.clone().map_or_else(Vec::new, |id| {
            vec![LiveReply::EffortSelected {
                command_id: id,
                session: session_id,
                effort,
                worker_generation,
            }]
        }),
        ResponseBody::SessionSelectFast {
            session_id,
            enabled,
            worker_generation,
            ..
        } => context.command_id.clone().map_or_else(Vec::new, |id| {
            vec![LiveReply::FastSelected {
                command_id: id,
                session: session_id,
                enabled,
                worker_generation,
            }]
        }),
        // W-flow inline identity: the agent-type RECEIPT — identity moves
        // on the `agent_type_selected` fact, so the reply carries only the
        // correlation id (never an install path).
        ResponseBody::SessionSelectAgentType { .. } => {
            context.command_id.clone().map_or_else(Vec::new, |id| {
                vec![LiveReply::AgentTypeBound { command_id: id }]
            })
        }
        ResponseBody::ProviderConfigure { provider, revision } => {
            context.command_id.clone().map_or_else(Vec::new, |id| {
                vec![LiveReply::ProviderConfigured {
                    command_id: id,
                    provider,
                    revision,
                }]
            })
        }
        ResponseBody::AccountOAuthStart {
            availability,
            flow_id,
            authorization_url,
            provider_origin,
            ..
        } => context
            .oauth_attempt
            .clone()
            .map_or_else(Vec::new, |attempt_id| {
                vec![LiveReply::OAuthStarted {
                    attempt_id,
                    availability,
                    flow_id,
                    authorization_url: authorization_url
                        .map(|url| url.expose_authorization_url().to_owned()),
                    provider_origin,
                }]
            }),
        ResponseBody::AccountOAuthStatus { flow_id, status } => {
            vec![LiveReply::OAuthFlowStatus { flow_id, status }]
        }
        // Cancel's answer needs no driver fact: the card already closed.
        ResponseBody::AccountOAuthCancel { .. } => Vec::new(),
        ResponseBody::AccountAdd { descriptor } => {
            context.command_id.clone().map_or_else(Vec::new, |id| {
                vec![LiveReply::AccountAdded {
                    command_id: id,
                    descriptor,
                }]
            })
        }
        // T2: parsed through the SAME `haider-client` helpers that built
        // the requests — one authority for the wire shapes. `Error` bodies
        // never reach these parsers (the arm below owns them), so a parse
        // failure here is a genuinely skewed daemon and maps to the tagged
        // failure reply.
        body @ ResponseBody::TranscriptionSecretGet { .. } => {
            match haider_client::transcription::secret_from_get_response(body) {
                Ok(secret) => vec![LiveReply::TranscriptionSecret { secret }],
                Err(error) => vec![LiveReply::TranscriptionSecretFailed {
                    op: crate::live::TranscriptionOp::Get,
                    message: error.to_string(),
                }],
            }
        }
        body @ ResponseBody::TranscriptionSecretSet { .. } => {
            match haider_client::transcription::present_from_set_response(body) {
                Ok(present) => vec![LiveReply::TranscriptionSecretStored { present }],
                Err(error) => vec![LiveReply::TranscriptionSecretFailed {
                    op: crate::live::TranscriptionOp::Set,
                    message: error.to_string(),
                }],
            }
        }
        ResponseBody::ProviderModelsProbe {
            provider,
            models,
            default_model,
        } => context
            .custom_probe
            .map(|attempt| {
                vec![LiveReply::CustomModelsProbed {
                    attempt,
                    provider,
                    models,
                    default_model,
                }]
            })
            .unwrap_or_default(),
        ResponseBody::Error {
            code,
            message,
            retryable,
            data,
        } => context.attach.clone().map_or_else(
            || {
                if let Some(attempt) = context.custom_probe {
                    let failure = match data.as_ref() {
                        Some(haider_rpc::ErrorData::ProviderProbeFailed { failure, .. }) => {
                            *failure
                        }
                        _ => haider_rpc::ProviderProbeFailureWire::Unknown,
                    };
                    return vec![LiveReply::CustomModelsProbeFailed {
                        attempt,
                        failure,
                        message: message.clone(),
                    }];
                }
                if let Some(haider_rpc::ErrorData::ProviderProbeFailed { provider, failure }) =
                    data.as_ref()
                    && let Some(command_id) = context.command_id.clone()
                {
                    return vec![LiveReply::ProviderProbeFailed {
                        command_id,
                        provider: provider.clone(),
                        failure: *failure,
                        message: message.clone(),
                        retryable,
                    }];
                }
                // TUI6.4: a STAGE request's error is identity-tagged from
                // this same context (stages carry no durable command id,
                // so `command_id` is None exactly when `login` context
                // exists without one — the login command itself has an
                // id and keeps the correlated `Failed` path).
                if context.command_id.is_none()
                    && let Some((_, _, attempt)) = context.login
                {
                    return vec![LiveReply::StageFailed {
                        attempt,
                        code: code.clone(),
                        message: message.clone(),
                    }];
                }
                if context.ssh_stage.is_some() {
                    return vec![LiveReply::SshProfileMutationFailed {
                        message: message.clone(),
                    }];
                }
                if context.ssh_test {
                    return vec![LiveReply::SshTestFailed {
                        code: code.clone(),
                        message: message.clone(),
                    }];
                }
                if let Some(attempt_id) = context.ssh_shell_open {
                    return vec![LiveReply::SshShellFailed {
                        attempt_id,
                        code: code.clone(),
                        message: message.clone(),
                    }];
                }
                // W5e-1b: `account.oauth_start` is NON-DURABLE, so its error
                // reply carries no command_id — the generic `Failed` path
                // cannot correlate it and the add card would wait at
                // "starting the loopback flow…" forever (observed live on
                // v0.0.18). Identity-tag it from the same context, exactly
                // as TUI6.4 does for a stage.
                if let Some(attempt_id) = context.oauth_attempt.clone() {
                    return vec![LiveReply::OAuthStartFailed {
                        attempt_id,
                        code: code.clone(),
                        message: message.clone(),
                    }];
                }
                if let Some(provider) = context.models_provider.clone() {
                    return vec![if let Some(epoch) = context.catalog_epoch {
                        LiveReply::ModelsRefreshFailedAt {
                            provider,
                            message: message.clone(),
                            epoch,
                        }
                    } else {
                        LiveReply::ModelsRefreshFailed {
                            provider,
                            message: message.clone(),
                        }
                    }];
                }
                // H4: a `hooks.list` error is identity-tagged the same way
                // — the read has no durable id, and its failure belongs on
                // the hooks screen, not an uncorrelated flash.
                if context.hooks_list {
                    return vec![LiveReply::HooksListFailed {
                        message: message.clone(),
                    }];
                }
                // U2: a `usage.report` error lands on the usage screen —
                // the same identity pattern.
                if context.usage_report {
                    return vec![LiveReply::UsageReportFailed {
                        message: message.clone(),
                    }];
                }
                // 954: a history-read failure is typed, never flattened
                // into an empty heatmap (the consumer-boundary law).
                if context.usage_history {
                    return vec![LiveReply::UsageHistoryRangeFailed {
                        message: message.clone(),
                    }];
                }
                if context.usage_today {
                    return vec![LiveReply::UsageHistoryDayFailed {
                        message: message.clone(),
                    }];
                }
                if context.queue_list {
                    return vec![LiveReply::QueueFailed {
                        message: message.clone(),
                    }];
                }
                if context.queue_mutation.is_some() {
                    // A stale fence comes back as RevisionConflict CARRYING
                    // the current revision in its message tail. The reply
                    // layer re-reads; parsing the number here would be a
                    // fragile substitute — the list read IS the refresh.
                    if code == "revision_conflict" {
                        return vec![LiveReply::QueueConflicted {
                            current_revision: 0,
                        }];
                    }
                    return vec![LiveReply::QueueFailed {
                        message: message.clone(),
                    }];
                }
                // A `session.fleet` error lands on the fleet screen — the
                // same identity pattern.
                if context.fleet {
                    return vec![LiveReply::FleetFailed {
                        message: message.clone(),
                    }];
                }
                // A `graph.status` error just clears the strip's in-flight
                // gate (background read — the held reduction stays).
                if context.graph.is_some() {
                    return vec![LiveReply::GraphFailed];
                }
                if let Some((session, operation)) = context.workflow_graph.clone() {
                    return vec![LiveReply::WorkflowGraphFailed {
                        session,
                        operation,
                        message: message.clone(),
                    }];
                }
                // T2: a transcription-secret error is identity-tagged with
                // its OPERATION — the failure lands on the talk flow (the
                // starting session or the setup card), never a bare flash.
                if let Some(op) = context.transcription {
                    return vec![LiveReply::TranscriptionSecretFailed {
                        op,
                        message: message.clone(),
                    }];
                }
                // B4b: an `artifact.put` error is identity-tagged from
                // this context, exactly as a stage's is — the request is
                // receipt-free, so the generic `Failed` path could never
                // find the chip whose upload died.
                if let Some((upload, surface)) = context.upload {
                    return vec![LiveReply::ArtifactUploadFailed {
                        upload,
                        surface,
                        message: message.clone(),
                    }];
                }
                // Round 5: a loom.list error is identity-tagged like the
                // other receipt-free reads — the reply releases the request
                // latch instead of stranding /loom in a permanent LOADING.
                if let Some(epoch) = context.loom_epoch {
                    return vec![LiveReply::LoomListFailed { epoch }];
                }
                if let Some(epoch) = context.loom_archive_epoch {
                    return vec![LiveReply::LoomArchiveFailed {
                        epoch,
                        message: message.clone(),
                    }];
                }
                if let Some((generation, epoch)) = context.loom_authoring {
                    return vec![LiveReply::LoomAuthorFailed {
                        generation,
                        epoch,
                        message: message.clone(),
                    }];
                }
                if context.list {
                    return vec![context.list_epoch.map_or(LiveReply::ListFailed, |epoch| {
                        LiveReply::ListFailedAt { epoch }
                    })];
                }
                vec![LiveReply::Failed {
                    command_id: context.command_id.clone(),
                    code: code.clone(),
                    message: message.clone(),
                    retryable,
                    presentation: data
                        .as_ref()
                        .and_then(haider_rpc::ErrorData::presentation)
                        .cloned(),
                }]
            },
            |session| {
                vec![LiveReply::AttachFailed {
                    session,
                    code: code.clone(),
                    message: message.clone(),
                    retryable,
                }]
            },
        ),
        // Account/menu bodies belong to M3's login card; unknown bodies are
        // tolerated, never fatal (forward-compat law).
        _ => Vec::new(),
    }
}

/// The driver facts one uncorrelated frame carries.
///
/// Unknown frames map to nothing (forward-compat law); frames that carry
/// cursor authority must NEVER take that path.
#[must_use]
pub fn map_frame(frame: WireFrame) -> Vec<LiveReply> {
    match frame {
        WireFrame::Event {
            attachment_id,
            session_id,
            envelope,
        } => vec![LiveReply::Event {
            attachment: attachment_id,
            session: session_id,
            envelope: Box::new(envelope),
        }],
        WireFrame::Lagged { attachment_id, .. } => vec![LiveReply::Lagged {
            attachment: attachment_id,
        }],
        // THE CATCH-UP BOUNDARY. This used to be dropped by the catch-all
        // below, on the claim that it "carries no state the cursor law
        // needs". It is the opposite: a hole in the MIDDLE of a replay is
        // caught by the next sequence, but a hole at its END has no next
        // sequence at all, and this marker is the only thing that says how
        // far the replay was supposed to reach (review W3c3 P1-2).
        WireFrame::AttachCaughtUp {
            attachment_id,
            high_water_seq,
        } => vec![LiveReply::CaughtUp {
            attachment: attachment_id,
            high_water_seq,
        }],
        WireFrame::ServerDraining { reason, .. } => vec![LiveReply::Draining { reason }],
        WireFrame::SessionSurfaceDelta {
            session_id,
            input: Some(input),
            ..
        } => vec![LiveReply::SurfaceInput {
            session: session_id,
            input,
        }],
        // W-INP: an embedding client steering this composer.
        WireFrame::SessionInputInjected { session_id, op } => vec![LiveReply::InputInjected {
            session: session_id,
            op,
        }],
        WireFrame::SessionRosterDelta { summaries } => vec![LiveReply::RosterUpdated {
            sessions: summaries,
        }],
        WireFrame::PeerMessageReceived { message } => vec![LiveReply::PeerReceived { message }],
        WireFrame::PeerDeliveryChanged { receipt } => {
            vec![LiveReply::PeerDeliveryChanged { receipt }]
        }
        WireFrame::ShellOpened { shell }
        | WireFrame::ShellState { shell }
        | WireFrame::ShellClosed { shell } => vec![LiveReply::ShellChanged { shell }],
        // This TUI tracks the individual lifecycle frames above. The
        // coalesced absolute-count notification is redundant, not a fault.
        WireFrame::ShellInventoryChanged { .. } => Vec::new(),
        WireFrame::ShellOutput { id, chunk_b64, .. } => {
            vec![LiveReply::SshShellOutput { id, chunk_b64 }]
        }
        // 970 owner item 3: the monitor DELIVERY lane. The report names its
        // own session, so the note lands on the right transcript without
        // needing request context.
        WireFrame::MonitorDelivery { report, .. } => vec![LiveReply::MonitorFired {
            session: report.session_id.clone(),
            report: Box::new(report),
        }],
        WireFrame::MonitorDeliveryCaughtUp {
            session_id,
            high_water_cursor,
            ..
        } => vec![LiveReply::MonitorCaughtUp {
            session: session_id,
            high_water_cursor,
        }],
        // This TUI is a publisher, not a consumer, of profile-level resident
        // binding signals. Name the known frame explicitly so it can never be
        // confused with the forward-compat fallback below.
        WireFrame::ResidentSessionBinding { .. } => Vec::new(),
        // `account.list_watch` signal: re-read the management snapshot so an
        // idle terminal follows another client's account or catalog change.
        WireFrame::AccountsChanged { revision } => {
            vec![LiveReply::ManagementChanged { revision }]
        }
        WireFrame::ProtocolError(error)
            if matches!(
                error.code.as_str(),
                "store_full" | "store_read_only" | "store_unavailable" | "store_healthy"
            ) =>
        {
            vec![LiveReply::ProfileDiagnostic {
                card: error
                    .presentation
                    .as_ref()
                    .map(|_| haider_protocol::menu::ErrorRecoveryCardKind::StoreUnwritable),
                presentation: error.presentation,
                failed_write_ids: error.failed_write_ids,
            }]
        }
        WireFrame::ProtocolError(error) => vec![LiveReply::Failed {
            command_id: None,
            code: error.code.clone(),
            message: error.message.clone(),
            retryable: !error.fatal,
            presentation: error.presentation,
        }],
        // Known traffic that is irrelevant to this TUI is named rather than
        // hidden under the fallback. `Unknown` is the deliberate
        // forward-compatibility drop: Serde maps a newer daemon's unknown
        // discriminant here without failing the connection.
        WireFrame::Hello(_)
        | WireFrame::Welcome(_)
        | WireFrame::Request { .. }
        | WireFrame::Response { .. }
        | WireFrame::HaiderCodePlanStatus { .. }
        | WireFrame::SessionSurfaceDelta { input: None, .. }
        | WireFrame::MenuAnswer { .. }
        | WireFrame::Ping { .. }
        | WireFrame::Pong { .. }
        | WireFrame::Unknown => Vec::new(),
        // `WireFrame` is non-exhaustive, so Rust requires a fallback. It must
        // not be silent: after an RPC crate upgrade, a newly known stateful
        // frame has to surface until this match gives it an explicit policy.
        _ => vec![LiveReply::Failed {
            command_id: None,
            code: "unsupported_frame".into(),
            message: "the TUI received a newly known RPC frame without a routing policy".into(),
            retryable: true,
            presentation: None,
        }],
    }
}
