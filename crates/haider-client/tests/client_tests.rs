#![cfg(unix)]
//! RpcClient + auto-spawn seam tests against in-process fake daemons.
//!
//! These pin the client-side W3c2 laws: request correlation, the R9
//! heartbeat deadlines on paused time, and the R8 skew rules — a live but
//! old daemon is diagnosed, never killed; no wire overlap is fatal; neither
//! ever spawns a competitor.
#![allow(clippy::expect_used)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use haider_client::{
    ClientCloseOutcome, ClientConfig, ConnectError, ConnectionState, ConnectionUsage,
    DisconnectReason, EnsureError, EnsureOptions, ProfileEnv, ShellExecError, ShellExecRequest,
    connect, ensure_daemon, resolve_profile, shell_exec,
};
use haider_protocol::ids::SessionId;
use haider_rpc::{
    Capability, CapabilitySet, CommandId, DEFAULT_FRAME_LIMIT, FEATURE_SESSION_PROMPT_FORK_V1,
    FEATURE_SHELL_EXEC_V1, FEATURE_TURN_CONTROL_V1, LifecyclePhase, ProtocolError, RequestBody,
    ResponseBody, WIRE_PROTOCOL_VERSION, Welcome, WireFrame, uds_codec,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

const LIMIT: usize = DEFAULT_FRAME_LIMIT;
const DESCRIPTOR_HYGIENE_HELPER_ROOT_ENV: &str = "HAIDER_DESCRIPTOR_HYGIENE_HELPER_ROOT";

/// MUTATION: attaching from zero must fail the requested cursor assertion.
/// The daemon's newer attach head leaves a raced append in the suffix.
#[tokio::test]
async fn control_attach_uses_one_snapshot_row_and_preserves_raced_suffix() {
    for head in [1_u64, 1000, u64::MAX] {
        let dir = short_dir();
        let endpoint = dir.path().join("control-head.sock");
        let reads = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&reads);
        let daemon = spawn_fake_daemon(
            &endpoint,
            Arc::new(AtomicUsize::new(0)),
            HelloReply::Welcome(welcome("profile-x", BTreeSet::new())),
            move |mut stream, mut decoder| {
                let reads = Arc::clone(&observed);
                async move {
                    loop {
                        let frames = read_frames(&mut stream, &mut decoder).await;
                        if frames.is_empty() {
                            return;
                        }
                        for frame in frames {
                            match frame {
                                WireFrame::Request {
                                    request_id,
                                    body: RequestBody::SessionRead { session_id, range },
                                } => {
                                    assert_eq!(
                                        range,
                                        haider_rpc::SeqRange {
                                            start_seq: 1,
                                            end_seq: 1
                                        },
                                        "control grant requested terminal history"
                                    );
                                    reads.fetch_add(1, Ordering::SeqCst);
                                    write_frame(
                                        &mut stream,
                                        &WireFrame::Response {
                                            request_id,
                                            body: ResponseBody::SessionRead {
                                                result: haider_rpc::SessionReadResult {
                                                    session_id,
                                                    range,
                                                    head_seq: head,
                                                    metadata: None,
                                                    latest_context_footprint: None,
                                                    running_tasks: None,
                                                    envelopes: vec![],
                                                },
                                            },
                                        },
                                    )
                                    .await;
                                }
                                WireFrame::Request {
                                    request_id,
                                    body:
                                        RequestBody::SessionAttachWithOrigin {
                                            session_id,
                                            after_seq,
                                            mode,
                                            sealed_replay,
                                            launch_origin,
                                        },
                                } => {
                                    assert_eq!(mode, haider_rpc::AttachMode::Control);
                                    assert!(!sealed_replay);
                                    assert!(launch_origin.is_none());
                                    write_frame(
                                        &mut stream,
                                        &WireFrame::Response {
                                            request_id,
                                            body: ResponseBody::SessionAttach {
                                                attachment_id: haider_rpc::AttachmentId::new(
                                                    "control-head-attachment",
                                                ),
                                                attach_state: haider_rpc::AttachState {
                                                    session_id,
                                                    requested_after_seq: after_seq,
                                                    replay_through_seq: head.saturating_add(1),
                                                    worker_generation: 7,
                                                    authority_epoch: 9,
                                                },
                                                launch_origin: None,
                                            },
                                        },
                                    )
                                    .await;
                                }
                                WireFrame::Ping { nonce } => {
                                    write_frame(&mut stream, &WireFrame::Pong { nonce }).await
                                }
                                _ => {}
                            }
                        }
                    }
                }
            },
        );
        let connected = connect(&endpoint, ClientConfig::default())
            .await
            .expect("control snapshot client");
        let response = connected
            .client
            .attach_control_at_head(SessionId::new("control-head-session"))
            .await
            .expect("bounded control grant");
        let ResponseBody::SessionAttach { attach_state, .. } = response else {
            panic!("control response: {response:?}");
        };
        assert_eq!(
            attach_state.requested_after_seq, head,
            "control attach replayed unrelated history"
        );
        assert_eq!(attach_state.replay_through_seq, head.saturating_add(1));
        assert_eq!(attach_state.worker_generation, 7);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert_live_peer_notified(connected.client.close());
        daemon.abort();
    }
}

#[tokio::test]
async fn control_attach_refusal_and_invalid_snapshot_never_grant_control() {
    let expected_session = SessionId::new("control-head-session");
    let snapshot = |session_id, range, head_seq| ResponseBody::SessionRead {
        result: haider_rpc::SessionReadResult {
            session_id,
            range,
            head_seq,
            metadata: None,
            latest_context_footprint: None,
            running_tasks: None,
            envelopes: vec![],
        },
    };
    let one = haider_rpc::SeqRange {
        start_seq: 1,
        end_seq: 1,
    };
    for refused in [
        ResponseBody::Error {
            code: "not_found".into(),
            message: "session absent".into(),
            retryable: true,
            data: None,
        },
        snapshot(SessionId::new("other-session"), one, 1000),
        snapshot(
            expected_session.clone(),
            haider_rpc::SeqRange {
                start_seq: 2,
                end_seq: 2,
            },
            1000,
        ),
        snapshot(expected_session.clone(), one, 0),
    ] {
        let dir = short_dir();
        let endpoint = dir.path().join("control-refusal.sock");
        let attachments = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&attachments);
        let reply = refused.clone();
        let daemon = spawn_fake_daemon(
            &endpoint,
            Arc::new(AtomicUsize::new(0)),
            HelloReply::Welcome(welcome("profile-x", BTreeSet::new())),
            move |mut stream, mut decoder| {
                let attachments = Arc::clone(&observed);
                let reply = reply.clone();
                async move {
                    loop {
                        let frames = read_frames(&mut stream, &mut decoder).await;
                        if frames.is_empty() {
                            return;
                        }
                        for frame in frames {
                            match frame {
                                WireFrame::Request { request_id, body } => {
                                    if matches!(body, RequestBody::SessionAttachWithOrigin { .. }) {
                                        attachments.fetch_add(1, Ordering::SeqCst);
                                    }
                                    write_frame(
                                        &mut stream,
                                        &WireFrame::Response {
                                            request_id,
                                            body: reply.clone(),
                                        },
                                    )
                                    .await;
                                }
                                WireFrame::Ping { nonce } => {
                                    write_frame(&mut stream, &WireFrame::Pong { nonce }).await
                                }
                                _ => {}
                            }
                        }
                    }
                }
            },
        );
        let connected = connect(&endpoint, ClientConfig::default())
            .await
            .expect("control refusal client");
        let response = connected
            .client
            .attach_control_at_head(expected_session.clone())
            .await
            .expect("snapshot refusal");
        assert_eq!(response, refused);
        assert_eq!(
            attachments.load(Ordering::SeqCst),
            0,
            "invalid snapshot granted control"
        );
        assert_live_peer_notified(connected.client.close());
        daemon.abort();
    }
}

/// These fixtures keep their serving loop alive until client EOF, so the peer
/// is controlled and must still be present when close synchronously notifies it.
fn assert_live_peer_notified(outcome: ClientCloseOutcome) {
    assert!(matches!(outcome, ClientCloseOutcome::PeerNotified));
}

fn short_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("hclt")
        .tempdir_in("/tmp")
        .expect("short temp dir")
}

fn welcome(profile_id: &str, features: BTreeSet<String>) -> Welcome {
    Welcome {
        protocol: WIRE_PROTOCOL_VERSION,
        instance_id: "fake-instance".into(),
        daemon_generation: 1,
        frame_limit: LIMIT as u32,
        profile_id: profile_id.into(),
        daemon_version: "0.0.1-fake".into(),
        lifecycle_phase: LifecyclePhase::Ready,
        capabilities_granted: CapabilitySet::from([Capability::View, Capability::Control]),
        features,
        user_command_withheld: false,
        encoding: None,
    }
}

async fn write_frame(stream: &mut UnixStream, frame: &WireFrame) {
    let bytes = uds_codec::encode(frame, LIMIT).expect("encode fake frame");
    stream.write_all(&bytes).await.expect("write fake frame");
}

/// Reads frames until at least one is available.
async fn read_frames(stream: &mut UnixStream, decoder: &mut uds_codec::Decoder) -> Vec<WireFrame> {
    let mut buffer = [0_u8; 8192];
    loop {
        let read = stream.read(&mut buffer).await.expect("fake server read");
        if read == 0 {
            return Vec::new();
        }
        let batch = decoder.push(&buffer[..read]);
        assert!(
            batch.error.is_none(),
            "fake server decode: {:?}",
            batch.error
        );
        if !batch.frames.is_empty() {
            return batch.frames;
        }
    }
}

/// A fake daemon that completes the handshake with the given Welcome and
/// then runs `serve` per accepted connection.
fn spawn_fake_daemon<F, Fut>(
    endpoint: &Path,
    accepted: Arc<AtomicUsize>,
    hello_reply: HelloReply,
    serve: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn(UnixStream, uds_codec::Decoder) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = UnixListener::bind(endpoint).expect("bind fake daemon");
    tokio::spawn(async move {
        let serve = Arc::new(serve);
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            accepted.fetch_add(1, Ordering::SeqCst);
            let reply = hello_reply.clone();
            let serve = Arc::clone(&serve);
            tokio::spawn(async move {
                let mut decoder = uds_codec::Decoder::new(LIMIT);
                let frames = read_frames(&mut stream, &mut decoder).await;
                let Some(WireFrame::Hello(hello)) = frames.first() else {
                    panic!("fake daemon expected Hello first");
                };
                assert!(
                    hello
                        .features_requested
                        .contains(haider_rpc::FEATURE_SESSION_ACTIVITY_V1),
                    "the real client must opt into typed session activity on every connection"
                );
                match reply {
                    HelloReply::Welcome(welcome) => {
                        write_frame(&mut stream, &WireFrame::Welcome(welcome)).await;
                        serve(stream, decoder).await;
                    }
                    HelloReply::Reject(error) => {
                        write_frame(&mut stream, &WireFrame::ProtocolError(error)).await;
                    }
                }
            });
        }
    })
}

#[derive(Clone)]
enum HelloReply {
    Welcome(Welcome),
    Reject(ProtocolError),
}

/// Echo server body: answers every Ping with a Pong and every Request with a
/// distinguishable error response carrying the request id in its message.
async fn echo_serve(mut stream: UnixStream, mut decoder: uds_codec::Decoder) {
    loop {
        let frames = read_frames(&mut stream, &mut decoder).await;
        if frames.is_empty() {
            return;
        }
        for frame in frames {
            match frame {
                WireFrame::Ping { nonce } => {
                    write_frame(&mut stream, &WireFrame::Pong { nonce }).await;
                }
                WireFrame::Request { request_id, .. } => {
                    write_frame(
                        &mut stream,
                        &WireFrame::Response {
                            request_id: request_id.clone(),
                            body: ResponseBody::Error {
                                code: "echo".into(),
                                message: format!("echo:{}", request_id.as_str()),
                                retryable: false,
                                data: None,
                            },
                        },
                    )
                    .await;
                }
                _ => {}
            }
        }
    }
}

fn list_body() -> RequestBody {
    RequestBody::SessionList {
        cursor: None,
        limit: 1,
        order: Default::default(),
    }
}

/// MUTATION CHECK: move the user-command feature gate after `request()`.
/// Expected runtime failure: the feature-deficient peer observes one
/// mutating shell request even though the typed helper returns unavailable.
#[tokio::test]
async fn user_command_feature_failure_sends_zero_rpc_requests() {
    let dir = short_dir();
    let probe = dir.path().join("user-command-feature-probe.sock");
    match std::os::unix::net::UnixListener::bind(&probe) {
        Ok(listener) => {
            drop(listener);
            std::fs::remove_file(&probe).expect("remove socket capability probe");
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(error) => panic!("bind socket capability probe: {error}"),
    }

    let endpoint = dir.path().join("user-command-feature.sock");
    let accepted = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let observed_requests = Arc::clone(&requests);
    let _daemon = spawn_fake_daemon(
        &endpoint,
        accepted,
        HelloReply::Welcome(welcome(
            "profile-x",
            BTreeSet::from([
                FEATURE_SHELL_EXEC_V1.to_owned(),
                FEATURE_TURN_CONTROL_V1.to_owned(),
            ]),
        )),
        move |mut stream, mut decoder| {
            let observed_requests = Arc::clone(&observed_requests);
            async move {
                loop {
                    let frames = read_frames(&mut stream, &mut decoder).await;
                    if frames.is_empty() {
                        return;
                    }
                    for frame in frames {
                        match frame {
                            WireFrame::Ping { nonce } => {
                                write_frame(&mut stream, &WireFrame::Pong { nonce }).await;
                            }
                            WireFrame::Request { .. } => {
                                observed_requests.fetch_add(1, Ordering::SeqCst);
                            }
                            _ => {}
                        }
                    }
                }
            }
        },
    );
    let connected = connect(&endpoint, ClientConfig::default())
        .await
        .expect("connect feature-deficient daemon");
    let error = shell_exec(
        &connected.client,
        &ShellExecRequest {
            command_id: CommandId::new("must-not-send"),
            session_id: SessionId::new("session"),
            worker_generation: 1,
            branch_id: None,
            agent_id: None,
            command: "printf should-not-run".into(),
            cwd: None,
        },
    )
    .await
    .expect_err("missing user-command semantics must reject before mutation");
    assert!(matches!(error, ShellExecError::FeatureUnavailable { .. }));
    tokio::task::yield_now().await;
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert_live_peer_notified(connected.client.close());
}

/// MUTATION CHECK: remove the additive-shape preflight from `begin_request`.
/// Expected runtime failure: the feature-deficient peer observes a prompt-cut
/// `session.fork` request instead of the SDK-local `missing_feature` result.
#[tokio::test]
async fn unnegotiated_prompt_fork_is_missing_feature_and_sends_nothing() {
    let dir = short_dir();
    let endpoint = dir.path().join("prompt-fork-feature.sock");
    let accepted = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let observed_requests = Arc::clone(&requests);
    let _daemon = spawn_fake_daemon(
        &endpoint,
        accepted,
        HelloReply::Welcome(welcome(
            "profile-x",
            BTreeSet::from([haider_rpc::FEATURE_SESSION_FORK_V1.to_owned()]),
        )),
        move |mut stream, mut decoder| {
            let observed_requests = Arc::clone(&observed_requests);
            async move {
                loop {
                    let frames = read_frames(&mut stream, &mut decoder).await;
                    if frames.is_empty() {
                        return;
                    }
                    for frame in frames {
                        match frame {
                            WireFrame::Ping { nonce } => {
                                write_frame(&mut stream, &WireFrame::Pong { nonce }).await;
                            }
                            WireFrame::Request { .. } => {
                                observed_requests.fetch_add(1, Ordering::SeqCst);
                            }
                            _ => {}
                        }
                    }
                }
            }
        },
    );
    let connected = connect(&endpoint, ClientConfig::default())
        .await
        .expect("connect feature-deficient daemon");
    let result = connected
        .client
        .begin_request(RequestBody::SessionFork {
            command_id: CommandId::new("prompt-fork-must-not-send"),
            session_id: SessionId::new("source-session"),
            worker_generation: 7,
            source_branch_id: None,
            fork_node_id: None,
            fork_seq: None,
            prompt: Some(haider_protocol::session_fork::SessionForkPromptSelector { seq: 41 }),
            name: None,
        })
        .await;
    assert!(matches!(
        result,
        Err(haider_client::ClientError::MissingFeature(
            FEATURE_SESSION_PROMPT_FORK_V1
        ))
    ));
    tokio::task::yield_now().await;
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert_live_peer_notified(connected.client.close());
}

#[tokio::test]
async fn responses_correlate_by_request_id_even_out_of_order() {
    let dir = short_dir();
    let endpoint = dir.path().join("fake.sock");
    let accepted = Arc::new(AtomicUsize::new(0));
    let features = haider_client::required_live_features();
    let _daemon = spawn_fake_daemon(
        &endpoint,
        Arc::clone(&accepted),
        HelloReply::Welcome(welcome("profile-x", features)),
        // Out-of-order responder: buffer two requests, answer the SECOND
        // first, then the first.
        |mut stream, mut decoder| async move {
            let mut requests = Vec::new();
            while requests.len() < 2 {
                for frame in read_frames(&mut stream, &mut decoder).await {
                    if let WireFrame::Request { request_id, .. } = frame {
                        requests.push(request_id);
                    }
                }
            }
            for request_id in requests.iter().rev() {
                write_frame(
                    &mut stream,
                    &WireFrame::Response {
                        request_id: request_id.clone(),
                        body: ResponseBody::Error {
                            code: "echo".into(),
                            message: format!("echo:{}", request_id.as_str()),
                            retryable: false,
                            data: None,
                        },
                    },
                )
                .await;
            }
            // Keep the connection open until the client goes away.
            let _ = read_frames(&mut stream, &mut decoder).await;
        },
    );

    let connected = connect(&endpoint, ClientConfig::default())
        .await
        .expect("connect fake daemon");
    let client = Arc::new(connected.client);
    let first = {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.request(list_body()).await })
    };
    let second = {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.request(list_body()).await })
    };
    let first = first.await.expect("join").expect("first response");
    let second = second.await.expect("join").expect("second response");
    // Each response landed on ITS request despite reversed wire order: both
    // messages echo a request id and the two differ.
    let text = |body: &ResponseBody| match body {
        ResponseBody::Error { message, .. } => message.clone(),
        other => panic!("unexpected body {other:?}"),
    };
    let (a, b) = (text(&first), text(&second));
    assert!(a.starts_with("echo:req-") && b.starts_with("echo:req-"));
    assert_ne!(a, b);
}

/// MUTATION CHECK: capture peer credentials after `UnixStream::into_split`
/// or substitute the profile owner diagnostic PID. Expected RUNTIME
/// failure: the retained kernel PID/UID no longer identify this fake server
/// process exactly.
#[tokio::test]
async fn connect_retains_kernel_authenticated_peer_credentials() {
    let dir = short_dir();
    let probe = dir.path().join("peer-credentials-probe.sock");
    match std::os::unix::net::UnixListener::bind(&probe) {
        Ok(listener) => {
            drop(listener);
            std::fs::remove_file(&probe).expect("remove socket capability probe");
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return,
        Err(error) => panic!("bind socket capability probe: {error}"),
    }
    let endpoint = dir.path().join("peer-credentials.sock");
    let accepted = Arc::new(AtomicUsize::new(0));
    let _daemon = spawn_fake_daemon(
        &endpoint,
        accepted,
        HelloReply::Welcome(welcome(
            "profile-x",
            haider_client::required_live_features(),
        )),
        echo_serve,
    );
    let connected = connect(&endpoint, ClientConfig::default())
        .await
        .expect("connect fake daemon");
    assert_eq!(connected.peer_credentials.pid, Some(std::process::id()));
    assert_eq!(
        connected.peer_credentials.uid,
        haider_client::effective_uid()
    );
    assert_live_peer_notified(connected.client.close());
}

// MUTATION CHECK: the R9 client heartbeat law — a ping unmatched for the
// pong deadline declares the connection dead. Mutating the heartbeat's
// deadline check (`>= pong_deadline` -> `false`, or skipping `fail`) must
// hang this paused-time test's `disconnected()` await (it is bounded by the
// outer timeout below and fails).
#[tokio::test(start_paused = true)]
async fn silent_server_trips_the_pong_deadline_on_paused_time() {
    let dir = short_dir();
    let endpoint = dir.path().join("fake.sock");
    let accepted = Arc::new(AtomicUsize::new(0));
    let _daemon = spawn_fake_daemon(
        &endpoint,
        Arc::clone(&accepted),
        HelloReply::Welcome(welcome(
            "profile-x",
            haider_client::required_live_features(),
        )),
        // Swallow everything after the handshake: no pongs, no responses.
        |mut stream, mut decoder| async move {
            loop {
                if read_frames(&mut stream, &mut decoder).await.is_empty() {
                    return;
                }
            }
        },
    );
    let connected = connect(&endpoint, ClientConfig::default())
        .await
        .expect("connect fake daemon");
    let started = tokio::time::Instant::now();
    let reason = tokio::time::timeout(Duration::from_secs(120), connected.client.disconnected())
        .await
        .expect("pong deadline must fire within the paused-time bound");
    assert_eq!(reason, DisconnectReason::PongTimeout);
    // The first ping waits one cadence (15 s); its 45 s deadline is checked
    // on that cadence, so death lands at exactly 60 virtual seconds.
    assert_eq!(started.elapsed(), Duration::from_secs(60));
}

/// MUTATION CHECK: allocate the event channel or start the heartbeat for a
/// one-shot client. Expected runtime failure: `take_events` returns a receiver
/// or the fake peer observes heartbeat traffic during virtual quiescence.
#[tokio::test(start_paused = true)]
async fn one_shot_connection_arms_neither_events_nor_heartbeat() {
    let dir = short_dir();
    let endpoint = dir.path().join("one-shot.sock");
    let accepted = Arc::new(AtomicUsize::new(0));
    let traffic = Arc::new(AtomicUsize::new(0));
    let observed_traffic = Arc::clone(&traffic);
    let _daemon = spawn_fake_daemon(
        &endpoint,
        accepted,
        HelloReply::Welcome(welcome("profile-x", BTreeSet::new())),
        move |mut stream, mut decoder| {
            let observed_traffic = Arc::clone(&observed_traffic);
            async move {
                loop {
                    let frames = read_frames(&mut stream, &mut decoder).await;
                    if frames.is_empty() {
                        return;
                    }
                    observed_traffic.fetch_add(frames.len(), Ordering::SeqCst);
                }
            }
        },
    );
    let connected = connect(
        &endpoint,
        ClientConfig {
            connection_usage: ConnectionUsage::OneShot,
            ping_interval: Duration::from_secs(1),
            pong_deadline: Duration::from_secs(3),
            ..ClientConfig::default()
        },
    )
    .await
    .expect("connect one-shot client");
    assert!(connected.client.take_events().is_none());
    tokio::time::sleep(Duration::from_secs(300)).await;
    tokio::task::yield_now().await;
    assert_eq!(traffic.load(Ordering::SeqCst), 0);
    assert_eq!(connected.client.state(), ConnectionState::Connected);
    assert_live_peer_notified(connected.client.close());
}

#[tokio::test(start_paused = true)]
async fn answered_pings_keep_the_connection_alive_on_paused_time() {
    let dir = short_dir();
    let endpoint = dir.path().join("fake.sock");
    let accepted = Arc::new(AtomicUsize::new(0));
    let _daemon = spawn_fake_daemon(
        &endpoint,
        Arc::clone(&accepted),
        HelloReply::Welcome(welcome(
            "profile-x",
            haider_client::required_live_features(),
        )),
        echo_serve,
    );
    let connected = connect(&endpoint, ClientConfig::default())
        .await
        .expect("connect fake daemon");
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert_eq!(connected.client.state(), ConnectionState::Connected);
    // The connection still serves requests after five virtual minutes of
    // pure heartbeat traffic.
    let body = connected
        .client
        .request(list_body())
        .await
        .expect("request after quiescence");
    assert!(matches!(body, ResponseBody::Error { .. }));
}

// MUTATION CHECK: R8's live-but-old rule — wire overlap with missing W3c
// features is an explicit diagnostic and the incumbent daemon is NEVER
// killed or replaced. Mutating `try_attach` to treat missing features as
// spawnable must fail the `Spawn`-variant assertion (the impossible daemon
// binary would be launched) and the still-serving assertion below.
#[tokio::test]
async fn live_but_old_daemon_is_diagnosed_and_never_killed() {
    let dir = short_dir();
    let store = dir.path().join("store");
    let env = ProfileEnv {
        profile_dir: Some(store),
        home: None,
        user_profile: None,
        model: None,
        runtime_dir: None,
        xdg_runtime_dir: None,
    };
    let mut profile = resolve_profile(&env).expect("resolve profile");
    // Point the profile's endpoint at our fake old daemon.
    profile.endpoint_path = dir.path().join("old.sock");
    let accepted = Arc::new(AtomicUsize::new(0));
    let _daemon = spawn_fake_daemon(
        &profile.endpoint_path,
        Arc::clone(&accepted),
        // Old daemon: valid v1 Welcome, NO feature families.
        HelloReply::Welcome(welcome(&profile.profile_id, BTreeSet::new())),
        echo_serve,
    );
    let options = EnsureOptions {
        // If ensure_daemon ever tried to spawn, this impossible binary
        // would surface as EnsureError::Spawn instead of MissingFeatures.
        daemon_binary: Some(PathBuf::from("/nonexistent/haiderd-must-not-run")),
        ..EnsureOptions::default()
    };
    let error = match ensure_daemon(&profile, options).await {
        Err(error) => error,
        Ok(_) => panic!("old daemon must not satisfy required features"),
    };
    match &error {
        EnsureError::MissingFeatures { missing, .. } => {
            assert!(missing.contains("session_mutation_v1"));
            assert!(missing.contains("turn_control_v1"));
        }
        other => panic!("expected MissingFeatures, got {other:?}"),
    }
    assert!(
        error
            .to_string()
            .contains("stop/upgrade the running daemon"),
        "skew diagnostic must instruct stop/upgrade: {error}"
    );
    // The incumbent keeps serving: it accepts a fresh connection afterward.
    let again = connect(&profile.endpoint_path, ClientConfig::default())
        .await
        .expect("old daemon must still be serving");
    assert_eq!(again.welcome.profile_id, profile.profile_id);
    assert!(accepted.load(Ordering::SeqCst) >= 2);
}

// MUTATION CHECK (R8 version skew): treat `protocol_version_mismatch` as a
// spawnable failure in `try_attach`. Expected failure: ensure_daemon tries
// the impossible daemon binary and this test sees EnsureError::Spawn
// instead of ProtocolMismatch.
#[tokio::test]
async fn no_wire_overlap_is_a_fatal_mismatch_and_never_spawns() {
    let dir = short_dir();
    let store = dir.path().join("store");
    let env = ProfileEnv {
        profile_dir: Some(store),
        home: None,
        user_profile: None,
        model: None,
        runtime_dir: None,
        xdg_runtime_dir: None,
    };
    let mut profile = resolve_profile(&env).expect("resolve profile");
    profile.endpoint_path = dir.path().join("mismatch.sock");
    let accepted = Arc::new(AtomicUsize::new(0));
    let _daemon = spawn_fake_daemon(
        &profile.endpoint_path,
        Arc::clone(&accepted),
        HelloReply::Reject(ProtocolError {
            code: "protocol_version_mismatch".into(),
            message: "client range 1..=1 does not overlap server range 9..=9".into(),
            fatal: true,
            presentation: None,
            failed_write_ids: Vec::new(),
        }),
        echo_serve,
    );
    let options = EnsureOptions {
        daemon_binary: Some(PathBuf::from("/nonexistent/haiderd-must-not-run")),
        ..EnsureOptions::default()
    };
    match ensure_daemon(&profile, options).await {
        Err(EnsureError::ProtocolMismatch(error)) => {
            assert_eq!(error.code, "protocol_version_mismatch");
        }
        Err(other) => panic!("expected ProtocolMismatch, got {other:?}"),
        Ok(_) => panic!("expected ProtocolMismatch, got a ready daemon"),
    }
    // Still serving; no competitor was spawned against it.
    let error = match connect(&profile.endpoint_path, ClientConfig::default()).await {
        Err(error) => error,
        Ok(_) => panic!("mismatching daemon must keep rejecting"),
    };
    assert!(matches!(error, ConnectError::Rejected(_)));
}

// MUTATION CHECK (R8 step 4): skip the Welcome.profile_id comparison in
// `try_attach`. Expected failure: the foreign-profile daemon below is
// attached instead of rejected with ProfileMismatch.
#[tokio::test]
async fn profile_mismatch_is_fatal() {
    let dir = short_dir();
    let store = dir.path().join("store");
    let env = ProfileEnv {
        profile_dir: Some(store),
        home: None,
        user_profile: None,
        model: None,
        runtime_dir: None,
        xdg_runtime_dir: None,
    };
    let mut profile = resolve_profile(&env).expect("resolve profile");
    profile.endpoint_path = dir.path().join("other.sock");
    let accepted = Arc::new(AtomicUsize::new(0));
    let _daemon = spawn_fake_daemon(
        &profile.endpoint_path,
        Arc::clone(&accepted),
        HelloReply::Welcome(welcome(
            "another-profile-entirely",
            haider_client::required_live_features(),
        )),
        echo_serve,
    );
    let options = EnsureOptions {
        daemon_binary: Some(PathBuf::from("/nonexistent/haiderd-must-not-run")),
        ..EnsureOptions::default()
    };
    match ensure_daemon(&profile, options).await {
        Err(EnsureError::ProfileMismatch { expected, actual }) => {
            assert_eq!(expected, profile.profile_id);
            assert_eq!(actual, "another-profile-entirely");
        }
        Err(other) => panic!("expected ProfileMismatch, got {other:?}"),
        Ok(_) => panic!("expected ProfileMismatch, got a ready daemon"),
    }
}

// MUTATION CHECK (client failure propagation): stop `route_frame` from
// failing the connection on a fatal ProtocolError. Expected failure: the
// pending request below hangs instead of resolving to the typed
// Fatal disconnect (bounded by the suite timeout).
#[tokio::test]
async fn fatal_protocol_error_frame_fails_pending_requests() {
    let dir = short_dir();
    let endpoint = dir.path().join("fatal.sock");
    let accepted = Arc::new(AtomicUsize::new(0));
    let _daemon = spawn_fake_daemon(
        &endpoint,
        Arc::clone(&accepted),
        HelloReply::Welcome(welcome(
            "profile-x",
            haider_client::required_live_features(),
        )),
        |mut stream, mut decoder| async move {
            // On the first request, answer with a fatal protocol error.
            loop {
                let frames = read_frames(&mut stream, &mut decoder).await;
                if frames.is_empty() {
                    return;
                }
                if frames
                    .iter()
                    .any(|frame| matches!(frame, WireFrame::Request { .. }))
                {
                    write_frame(
                        &mut stream,
                        &WireFrame::ProtocolError(ProtocolError {
                            code: "overloaded".into(),
                            message: "fatal fake".into(),
                            fatal: true,
                            presentation: None,
                            failed_write_ids: Vec::new(),
                        }),
                    )
                    .await;
                    return;
                }
            }
        },
    );
    // Starvation-proofed (W5f-3): under full-gate CPU contention the
    // client's own keepalive deadline could beat the fake daemon's fatal
    // frame, resolving the request to a DIFFERENT disconnect variant and
    // flaking this fixture. The property under test is frame routing, not
    // keepalive timing — give the keepalive room starvation cannot beat.
    let config = ClientConfig {
        ping_interval: Duration::from_secs(120),
        pong_deadline: Duration::from_secs(120),
        ..ClientConfig::default()
    };
    let connected = connect(&endpoint, config)
        .await
        .expect("connect fake daemon");
    let error = connected
        .client
        .request(list_body())
        .await
        .expect_err("fatal error must fail the pending request");
    match error {
        haider_client::ClientError::Disconnected(DisconnectReason::Fatal(protocol_error)) => {
            assert_eq!(protocol_error.code, "overloaded");
        }
        other => panic!("expected fatal disconnect, got {other:?}"),
    }
}

/// P0 regression pin: a healthy heartbeat cannot keep one unanswered RPC
/// pending forever. The continuous deadline starts before writer admission and
/// retires the connection with a branchable reason when no response arrives.
#[tokio::test]
async fn unanswered_request_reaches_typed_continuous_deadline() {
    let dir = short_dir();
    let endpoint = dir.path().join("request-deadline.sock");
    let accepted = Arc::new(AtomicUsize::new(0));
    let _daemon = spawn_fake_daemon(
        &endpoint,
        Arc::clone(&accepted),
        HelloReply::Welcome(welcome("profile-timeout", BTreeSet::new())),
        |mut stream, mut decoder| async move {
            loop {
                let frames = read_frames(&mut stream, &mut decoder).await;
                if frames.is_empty() {
                    return;
                }
                if frames
                    .iter()
                    .any(|frame| matches!(frame, WireFrame::Request { .. }))
                {
                    std::future::pending::<()>().await;
                }
            }
        },
    );
    let timeout = Duration::from_millis(50);
    let connected = connect(
        &endpoint,
        ClientConfig {
            request_timeout: timeout,
            ping_interval: Duration::from_secs(120),
            pong_deadline: Duration::from_secs(120),
            ..ClientConfig::default()
        },
    )
    .await
    .expect("connect fake daemon");

    let error = connected
        .client
        .request(list_body())
        .await
        .expect_err("unanswered request must time out");
    assert!(matches!(
        error,
        haider_client::ClientError::Disconnected(DisconnectReason::RequestTimeout {
            ref request_id,
            timeout: observed,
        }) if request_id == "req-1" && observed == timeout
    ));
    assert!(matches!(
        connected.client.state(),
        ConnectionState::Disconnected(DisconnectReason::RequestTimeout { .. })
    ));
}

/// W3c2 review finding 1: a request racing `Shared::fail` must never orphan
/// its pending sender. The fix places the disconnect check INSIDE the
/// pending lock, so either the flip is visible before insert (typed error,
/// nothing inserted) or the sender lands before fail's one-time clear and the
/// clear drops it (the receiver resolves with the typed disconnect). The
/// race window itself is not black-box constructible, so this is the
/// r2-precedented executing source guard on the ordering, beside the
/// behavioral request-after-disconnect pin below.
///
/// The correlation and ordering live in `begin_correlated_encoded`;
/// `begin_request` and `begin_correlated_frame` are wrappers after lane PK
/// added a segmented `artifact.put` encoding path. There is still exactly ONE
/// copy of this ordering to guard.
///
/// MUTATION CHECK: move the `ConnectionState::Disconnected` early-return in
/// `RpcClient::begin_correlated_encoded` back above the `pending.lock()`
/// acquisition. Expected failure: the position assertions below invert.
#[test]
fn request_disconnect_check_sits_inside_the_pending_lock() {
    let source = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/client.rs"),
    )
    .expect("client source");
    let function_start = source
        .find("async fn begin_correlated_encoded")
        .expect("begin_correlated_encoded fn");
    let open_brace = source[function_start..]
        .find('{')
        .map(|offset| function_start + offset)
        .expect("begin_correlated_encoded opening brace");
    let mut brace_depth = 0_usize;
    let function_end = source[open_brace..]
        .char_indices()
        .find_map(|(offset, character)| match character {
            '{' => {
                brace_depth += 1;
                None
            }
            '}' => {
                brace_depth -= 1;
                (brace_depth == 0).then_some(open_brace + offset + character.len_utf8())
            }
            _ => None,
        })
        .expect("begin_correlated_encoded closing brace");
    let body = &source[open_brace..function_end];
    let lock = body
        .find("self.shared.pending.lock()")
        .expect("pending lock acquisition inside request");
    let check = body
        .find("ConnectionState::Disconnected(reason) = self.state()")
        .expect("disconnect check inside request");
    let insert = body.find("pending.insert(").expect("pending insert");
    assert!(
        lock < check,
        "the disconnect check must run under the pending lock (fail flips \
         state before its one-time clear takes the same lock)"
    );
    assert!(
        check < insert,
        "the check precedes the insert so nothing is inserted after the flip"
    );
}

/// Behavioral half of the pin: once the client observes a disconnect, a new
/// `request()` resolves with the typed reason — it must never hang.
#[tokio::test]
async fn request_after_observed_disconnect_resolves_with_the_typed_reason() {
    let dir = short_dir();
    let endpoint = dir.path().join("post-disconnect.sock");
    let accepted = Arc::new(AtomicUsize::new(0));
    let _daemon = spawn_fake_daemon(
        &endpoint,
        Arc::clone(&accepted),
        HelloReply::Welcome(welcome(
            "profile-x",
            haider_client::required_live_features(),
        )),
        |stream, _decoder| async move {
            // Close immediately after the handshake: the client's reader
            // observes EOF and fails the connection.
            drop(stream);
        },
    );
    let connected = connect(&endpoint, ClientConfig::default())
        .await
        .expect("connect fake daemon");
    let reason = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        connected.client.disconnected(),
    )
    .await
    .expect("disconnect observed");
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        connected.client.request(list_body()),
    )
    .await
    .expect("request resolves instead of hanging");
    match outcome {
        Err(haider_client::ClientError::Disconnected(observed)) => {
            assert_eq!(observed, reason, "the first disconnect reason wins");
        }
        Err(other) => panic!("expected the typed disconnect, got {other:?}"),
        Ok(body) => panic!("expected the typed disconnect, got Ok({body:?})"),
    }
}

/// Launcher wait law: the retained child that authenticated as the endpoint
/// winner must not enter the 40 x 25 ms race-loser reap grace. A different or
/// unavailable peer PID remains conservatively eligible for that grace.
#[test]
fn authenticated_daemon_candidate_is_not_treated_as_a_race_loser() {
    use haider_client::spawn::authenticated_peer_is_candidate;

    assert!(authenticated_peer_is_candidate(Some(41), 41));
    assert!(!authenticated_peer_is_candidate(Some(42), 41));
    assert!(!authenticated_peer_is_candidate(None, 41));
}

/// A launcher may spawn a candidate and then attach to another launcher's
/// authenticated winner. The losing child exiting 75 is not ownership proof,
/// so an ephemeral caller must receive no token capable of shutting down the
/// winner.
///
/// MUTATION CHECK: infer ownership from `spawned && !race_lost`, or retain the
/// losing child as the winner. Expected runtime failure: `ownership` becomes
/// `Some` even though the authenticated peer PID is this test process rather
/// than the spawned candidate PID.
#[tokio::test]
async fn racing_launcher_never_owns_the_other_launchers_winner() {
    use std::os::unix::fs::PermissionsExt;

    let dir = short_dir();
    let probe = dir.path().join("probe.sock");
    match std::os::unix::net::UnixListener::bind(&probe) {
        Ok(listener) => drop(listener),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("local IPC is sandbox-denied; race-loser host pin skipped");
            return;
        }
        Err(error) => panic!("probe Unix listener: {error}"),
    }
    let _ = std::fs::remove_file(&probe);

    let store = dir.path().join("store");
    let env = ProfileEnv {
        profile_dir: Some(store),
        home: None,
        user_profile: None,
        model: None,
        runtime_dir: None,
        xdg_runtime_dir: None,
    };
    let mut profile = resolve_profile(&env).expect("resolve profile");
    profile.endpoint_path = dir.path().join("race.sock");
    let marker = dir.path().join("candidate-started");
    let candidate = dir.path().join("losing-haiderd");
    std::fs::write(
        &candidate,
        format!(
            "#!/bin/sh\n: > '{}'\nsleep 0.2\nexit {}\n",
            marker.display(),
            haider_client::RACE_LOSER_EXIT_CODE
        ),
    )
    .expect("write losing candidate");
    let mut permissions = std::fs::metadata(&candidate)
        .expect("candidate metadata")
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&candidate, permissions).expect("candidate executable");

    let endpoint = profile.endpoint_path.clone();
    let profile_id = profile.profile_id.clone();
    let winner = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + haider_platform::TEST_WAIT_TIMEOUT;
        while !marker.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "losing candidate start marker deadline"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Bind the winner's endpoint once the losing candidate has started.
        // spawn_fake_daemon returns the JoinHandle of an INFINITE accept loop
        // that only resolves when the listener closes; awaiting it here would
        // hang the winner task (and `winner.await` below) forever. Hold the
        // handle in scope for intent — dropping it detaches the loop, which
        // keeps serving the endpoint for the rest of the test.
        let _daemon = spawn_fake_daemon(
            &endpoint,
            Arc::new(AtomicUsize::new(0)),
            HelloReply::Welcome(welcome(
                &profile_id,
                haider_client::required_live_features(),
            )),
            echo_serve,
        );
    });

    let ensured = ensure_daemon(
        &profile,
        EnsureOptions {
            startup_deadline: Duration::from_secs(5),
            daemon_binary: Some(candidate),
            ..EnsureOptions::default()
        },
    )
    .await
    .expect("losing launcher attaches to winner");
    // The winner task detaches the fake daemon internally and returns unit;
    // await it only to surface a panic (e.g. the start-marker deadline).
    winner.await.expect("winner binds after candidate spawn");
    assert!(ensured.spawned);
    assert!(ensured.race_lost);
    assert!(
        ensured.ownership.is_none(),
        "a losing launcher must never own the authenticated winner"
    );
    assert_live_peer_notified(ensured.client.close());
}

/// A closed handshake is not itself permission to spawn. Once a prior
/// missing/refused endpoint has authorized one candidate, however, the stale
/// Unix socket may disappear between connect and Hello and yield EOF while
/// that candidate claims the endpoint. The launcher must keep polling the
/// same candidate within its existing startup deadline.
///
/// MUTATION CHECK: make every closed handshake fatal in `ensure_daemon`.
/// Expected runtime failure: the first post-spawn EOF escapes instead of the
/// second handshake attaching to the winner. Making EOF spawnable also fails
/// the pre-spawn half by trying the impossible candidate.
#[tokio::test]
async fn closed_handshake_is_retried_only_after_a_spawnable_failure_authorizes_a_candidate() {
    use std::os::unix::fs::PermissionsExt;

    let dir = short_dir();
    let store = dir.path().join("store");
    let env = ProfileEnv {
        profile_dir: Some(store),
        home: None,
        user_profile: None,
        model: None,
        runtime_dir: None,
        xdg_runtime_dir: None,
    };
    let mut profile = resolve_profile(&env).expect("resolve profile");
    profile.endpoint_path = dir.path().join("closed-then-ready.sock");

    let listener = UnixListener::bind(&profile.endpoint_path).expect("bind closing incumbent");
    let closing_incumbent = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept initial handshake");
        let mut decoder = uds_codec::Decoder::new(LIMIT);
        assert!(matches!(
            read_frames(&mut stream, &mut decoder).await.first(),
            Some(WireFrame::Hello(_))
        ));
        drop(stream);
    });
    let error = match ensure_daemon(
        &profile,
        EnsureOptions {
            daemon_binary: Some(PathBuf::from("/nonexistent/haiderd-must-not-run")),
            ..EnsureOptions::default()
        },
    )
    .await
    {
        Err(error) => error,
        Ok(_) => panic!("pre-spawn closed handshake must remain fatal"),
    };
    assert!(matches!(
        error,
        EnsureError::Connect(ConnectError::ClosedDuringHandshake)
    ));
    closing_incumbent.await.expect("closing incumbent joins");
    std::fs::remove_file(&profile.endpoint_path).expect("remove closing incumbent socket");

    let marker = dir.path().join("candidate-started");
    let candidate = dir.path().join("losing-haiderd");
    std::fs::write(
        &candidate,
        format!(
            "#!/bin/sh\n: > '{}'\nsleep 0.4\nexit {}\n",
            marker.display(),
            haider_client::RACE_LOSER_EXIT_CODE
        ),
    )
    .expect("write losing candidate");
    let mut permissions = std::fs::metadata(&candidate)
        .expect("candidate metadata")
        .permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&candidate, permissions).expect("candidate executable");

    let endpoint = profile.endpoint_path.clone();
    let profile_id = profile.profile_id.clone();
    let winner = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + haider_platform::TEST_WAIT_TIMEOUT;
        while !marker.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "candidate start marker deadline"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let listener = UnixListener::bind(&endpoint).expect("bind eventual winner");

        let (mut first, _) = listener.accept().await.expect("accept transient handshake");
        let mut first_decoder = uds_codec::Decoder::new(LIMIT);
        assert!(matches!(
            read_frames(&mut first, &mut first_decoder).await.first(),
            Some(WireFrame::Hello(_))
        ));
        drop(first);

        let (mut second, _) = listener.accept().await.expect("accept retried handshake");
        let mut second_decoder = uds_codec::Decoder::new(LIMIT);
        assert!(matches!(
            read_frames(&mut second, &mut second_decoder).await.first(),
            Some(WireFrame::Hello(_))
        ));
        write_frame(
            &mut second,
            &WireFrame::Welcome(welcome(
                &profile_id,
                haider_client::required_live_features(),
            )),
        )
        .await;
        echo_serve(second, second_decoder).await;
    });

    let ensured = ensure_daemon(
        &profile,
        EnsureOptions {
            startup_deadline: Duration::from_secs(5),
            daemon_binary: Some(candidate),
            ..EnsureOptions::default()
        },
    )
    .await
    .expect("post-spawn closed handshake is retried");
    assert!(ensured.spawned);
    assert!(ensured.race_lost);
    assert!(ensured.ownership.is_none());
    assert_live_peer_notified(ensured.client.close());
    drop(ensured);
    tokio::time::timeout(haider_platform::TEST_WAIT_TIMEOUT, winner)
        .await
        .expect("winner join deadline")
        .expect("winner joins after client closes");
}

/// MUTATION CHECK: remove the `pre_exec` descriptor sweep from
/// `spawn_daemon`. Expected RUNTIME failure: a non-CLOEXEC socket end
/// planted at a high descriptor (the macOS `pipe()`+`fcntl` race shape)
/// survives into the long-lived daemon, so the local end never sees EOF and
/// the timed read below reports a leak instead of a clean close.
#[test]
fn spawned_daemon_inherits_no_descriptors_beyond_stdio() {
    if let Some(root) = std::env::var_os(DESCRIPTOR_HYGIENE_HELPER_ROOT_ENV) {
        assert_spawned_daemon_inherits_no_descriptors_beyond_stdio(Path::new(&root));
        return;
    }

    let root = tempfile::tempdir().expect("profile root");
    let status = std::process::Command::new(
        std::env::current_exe().expect("descriptor-hygiene test executable"),
    )
    .args([
        "--exact",
        "spawned_daemon_inherits_no_descriptors_beyond_stdio",
        "--nocapture",
    ])
    .env(DESCRIPTOR_HYGIENE_HELPER_ROOT_ENV, root.path())
    // The real daemon owns a machine-user-wide lockdown root. Give this
    // black-box launch an isolated machine-user home without racing other
    // tests through process-global environment mutation.
    .env("HOME", root.path())
    .env("USERPROFILE", root.path())
    .status()
    .expect("spawn descriptor-hygiene helper");
    assert!(
        status.success(),
        "descriptor-hygiene helper failed: {status}"
    );
}

fn assert_spawned_daemon_inherits_no_descriptors_beyond_stdio(root: &Path) {
    use haider_client::spawn::spawn_daemon_retained;
    use std::io::Read;

    let store_dir = root.join("store");
    std::fs::create_dir_all(&store_dir).expect("store dir");
    let env = ProfileEnv {
        profile_dir: Some(store_dir),
        home: None,
        user_profile: None,
        model: None,
        runtime_dir: None,
        xdg_runtime_dir: None,
    };
    let profile = resolve_profile(&env).expect("resolve profile");

    // Plant a deliberately non-CLOEXEC peer end at a high descriptor — the
    // exact artifact the macOS pipe()+fcntl race leaves behind in a spawned
    // launcher.
    let (mut mine, theirs) = std::os::unix::net::UnixStream::pair().expect("socket pair");
    let planted = rustix::io::fcntl_dupfd_cloexec(&theirs, 333).expect("dup to high fd");
    rustix::io::fcntl_setfd(&planted, rustix::io::FdFlags::empty()).expect("clear cloexec");
    drop(theirs);

    // Honor CARGO_TARGET_DIR: under a redirected target (the Linux container
    // verification uses target-linux/) the manifest-relative default would
    // name the HOST's binary — a foreign-platform executable that dies on
    // exec and fakes a liveness failure.
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let binary = target_dir.join("debug/haiderd");
    assert!(
        binary.exists(),
        "haiderd binary missing; build workspace binaries before the client suite"
    );
    let mut child = spawn_daemon_retained(&profile, &binary).expect("spawn daemon");
    // The leak is only observable while the daemon LIVES: a dead daemon
    // closes its inherited copy and fakes a clean EOF. Prove liveness first.
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "daemon candidate must stay alive for the descriptor-hygiene read"
    );

    // Drop every local copy of the peer end. If the daemon inherited the
    // planted descriptor the pair stays open and the timed read never sees
    // EOF; with the sweep in place the read completes with a clean close.
    drop(planted);
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut sink = [0u8; 1];
        let _ = sender.send(mine.read(&mut sink));
    });
    let outcome = receiver.recv_timeout(std::time::Duration::from_secs(30));
    let _ = child.kill();
    let _ = child.wait();
    assert!(
        matches!(outcome, Ok(Ok(0))),
        "daemon holds a leaked descriptor: {outcome:?}"
    );
}

/// MUTATION CHECK: move the additive gate after begin_request. The legacy
/// daemon would see an unsupported idle subscription, violating absence.
#[tokio::test]
async fn peer_idle_feature_absence_sends_no_request() {
    let dir = short_dir();
    let endpoint = dir.path().join("peer-old.sock");
    let requests = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&requests);
    let daemon = spawn_fake_daemon(
        &endpoint,
        Arc::new(AtomicUsize::new(0)),
        HelloReply::Welcome(welcome(
            "profile-x",
            BTreeSet::from([haider_rpc::FEATURE_PEER_MESSAGING_V1.into()]),
        )),
        move |mut stream, mut decoder| {
            let requests = Arc::clone(&observed);
            async move {
                loop {
                    let frames = read_frames(&mut stream, &mut decoder).await;
                    if frames.is_empty() {
                        return;
                    }
                    for frame in frames {
                        match frame {
                            WireFrame::Request { .. } => {
                                requests.fetch_add(1, Ordering::SeqCst);
                            }
                            WireFrame::Ping { nonce } => {
                                write_frame(&mut stream, &WireFrame::Pong { nonce }).await
                            }
                            _ => {}
                        }
                    }
                }
            }
        },
    );
    let connected = connect(&endpoint, ClientConfig::default())
        .await
        .expect("connect legacy peer");
    let result = haider_client::peer_messaging(&connected.client)
        .expect("legacy peer surface")
        .notify_when_idle("session:target@device")
        .await;
    assert!(matches!(
        result,
        Err(haider_client::PeerClientError::Client(
            haider_client::ClientError::MissingFeature(haider_rpc::FEATURE_PEER_AGENT_INJECTION_V1)
        ))
    ));
    tokio::task::yield_now().await;
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert_live_peer_notified(connected.client.close());
    daemon.abort();
}

/// Idle notification is a live one-shot subscription, not a bounded ordinary
/// request. The daemon keeps ping/pong active while its target remains busy.
#[tokio::test]
async fn peer_idle_wait_outlives_request_timeout_and_services_keepalive() {
    const REQUEST_BUDGET: Duration = Duration::from_millis(50);
    // The target waits three ordinary request budgets before idle. Keepalive
    // runs five times per request budget, proving it stays active in the wait.
    const IDLE_DELAY: Duration = REQUEST_BUDGET.saturating_mul(3);
    let dir = short_dir();
    let endpoint = dir.path().join("peer-idle.sock");
    let pings = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&pings);
    let daemon = spawn_fake_daemon(
        &endpoint,
        Arc::new(AtomicUsize::new(0)),
        HelloReply::Welcome(welcome(
            "profile-x",
            BTreeSet::from([
                haider_rpc::FEATURE_PEER_MESSAGING_V1.into(),
                haider_rpc::FEATURE_PEER_AGENT_INJECTION_V1.into(),
            ]),
        )),
        move |mut stream, mut decoder| {
            let pings = Arc::clone(&observed);
            async move {
                let mut pending = None;
                let idle = tokio::time::sleep(IDLE_DELAY);
                tokio::pin!(idle);
                loop {
                    tokio::select! {
                        () = &mut idle, if pending.is_some() => {
                            let request_id = pending.take().expect("pending idle request");
                            write_frame(&mut stream, &WireFrame::Response {
                                request_id,
                                body: ResponseBody::PeerNotifyWhenIdle { agent: haider_client::PeerDescriptor {
                                    id: "target".into(), device_id: "device".into(), name: "builder".into(),
                                    kind: haider_client::PeerKind::HaiderSession, workspace: "/work".into(),
                                    model: "model".into(), state: haider_client::PeerState::Idle,
                                    started_at: 1, last_seen: 2,
                                } },
                            }).await;
                        }
                        frames = read_frames(&mut stream, &mut decoder) => {
                            if frames.is_empty() { return; }
                            for frame in frames {
                                match frame {
                                    WireFrame::Request { request_id, body: RequestBody::PeerNotifyWhenIdle { to } } => {
                                        assert_eq!(to, "session:target@device");
                                        assert!(pending.is_none(), "one subscription only");
                                        pending = Some(request_id);
                                        idle.as_mut().reset(tokio::time::Instant::now() + IDLE_DELAY);
                                    }
                                    WireFrame::Ping { nonce } => {
                                        pings.fetch_add(1, Ordering::SeqCst);
                                        write_frame(&mut stream, &WireFrame::Pong { nonce }).await;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        },
    );
    let connected = connect(
        &endpoint,
        ClientConfig {
            request_timeout: REQUEST_BUDGET,
            ping_interval: REQUEST_BUDGET / 5,
            pong_deadline: REQUEST_BUDGET,
            ..ClientConfig::default()
        },
    )
    .await
    .expect("connect idle peer");
    let agent = haider_client::peer_messaging(&connected.client)
        .expect("peer surface")
        .notify_when_idle("session:target@device")
        .await
        .expect("notice after normal request timeout");
    assert_eq!(agent.state, haider_client::PeerState::Idle);
    assert_eq!(agent.address(), "session:target@device");
    assert!(
        pings.load(Ordering::SeqCst) >= 2,
        "keepalive continued during target work"
    );
    assert_live_peer_notified(connected.client.close());
    daemon.abort();
}
