#![cfg(test)]
#![allow(
    clippy::disallowed_methods,
    reason = "Synthetic CLI integration modules seed raw account/catalog fixtures and persistence failures."
)]
#![allow(clippy::expect_used)] // tests may expect; the lint guards src/ only
//! Black-box tests for the `haider` binary surface.

#[cfg(unix)]
#[path = "support/daemon_identity.rs"]
mod daemon_identity;

use haider_protocol::EventPayload;
use haider_protocol::effect::{AuthorizationVerdict, EffectPhase};
use haider_protocol::envelope::RawEnvelope;
use haider_protocol::error::{ErrorAction, ErrorCode, ErrorPresentation, ErrorScope};
use haider_protocol::ids::{ArtifactRef, RunId, SessionId};
use haider_protocol::item::{ItemDelta, ItemEvent, TurnItem};
use haider_protocol::state::RunState;
use haider_protocol::task::{TaskEventPayload, TaskTerminalState};
#[cfg(unix)]
use std::fs::{OpenOptions, TryLockError};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::io::{self, BufRead, BufReader};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[allow(dead_code)]
#[path = "../src/lib.rs"]
mod cli_main;

use cli_main::account::{AccountCommand, parse_account_command};
use cli_main::hooks::{HooksCommand, parse_hooks_command};
use cli_main::run::{
    EX_BLOCKED, EX_CANCELLED, EX_IOERR, EX_PROTOCOL, EX_PROVIDER, EX_SOFTWARE, EX_TIMEOUT,
    EX_UNAVAILABLE, EX_USAGE, ProviderSelection, RunAction, RunOptions, RunOutput,
    exit_code_for_error, exit_code_for_result, parse_run_options, read_stdin_prompt_from,
    write_final,
};
use cli_main::{ImportDispatch, ImportSource, parse_import_dispatch};
use haider_client::{
    DisconnectReason, EnsureError, HeadlessBlockingReason, HeadlessFailureCode, HeadlessOutcome,
    HeadlessPermissionDenial, HeadlessRunError, HeadlessRunEvents, HeadlessRunFailure,
    HeadlessRunResult, load_image_attachment,
};

const DEFAULT_FAKE_SCRIPT: &str = concat!(
    r#"[{"step":"emit_text","text":"fake response: hello"},{"step":"finish","reason":"end_turn"},"#,
    r#"{"step":"emit_text","text":"fake response: hello"},{"step":"finish","reason":"end_turn"},"#,
    r#"{"step":"emit_text","text":"fake response: hello"},{"step":"finish","reason":"end_turn"},"#,
    r#"{"step":"emit_text","text":"fake response: hello"},{"step":"finish","reason":"end_turn"}]"#,
);
const PREBUILT_DAEMON_ENV: &str = "HAIDER_TEST_SIBLINGS_PREBUILT";

struct HaiderCommand {
    command: Command,
    _profile_root: tempfile::TempDir,
    profile: PathBuf,
}

impl Deref for HaiderCommand {
    type Target = Command;

    fn deref(&self) -> &Self::Target {
        &self.command
    }
}

impl DerefMut for HaiderCommand {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.command
    }
}

fn haider() -> HaiderCommand {
    ensure_haiderd_present();
    let profile_root = tempfile::tempdir().expect("temporary CLI profile parent");
    let profile = profile_root.path().join("profile");
    let mut command = Command::new(env!("CARGO_BIN_EXE_haider"));
    // Hermetic workspace: the daemon's project-instruction walk climbs to
    // the filesystem root, so an inherited repo cwd would let the OWNER'S
    // real ~/AGENTS.md into every test daemon's prompt and journal.
    let workspace = profile_root.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace dir");
    configure_test_home(&mut command, &profile);
    command
        .current_dir(&workspace)
        .env("HAIDER_PROFILE_DIR", &profile)
        // Lockdown and other machine-user-global subsystems must never escape
        // this nominally hermetic profile into the developer's real home.
        // `configure_test_home` is also the one authority used by attached
        // helper commands and parent-side endpoint resolution.
        .env_remove("HAIDER_MODEL")
        // Hermetic accounts: startup auto-adoption (A2) would otherwise read
        // the HOST machine's real codex/Claude credentials into this
        // throwaway profile — "no active account" tests stop being true.
        .env("HAIDER_DISCOVERY_DISABLED", "1")
        // These real-binary tests pin the ordinary uninstrumented stack path.
        .env_remove("HAIDER_PHASE_TRACE_DIR")
        .env("HAIDER_TEST_FAKE_PROVIDER", DEFAULT_FAKE_SCRIPT);
    HaiderCommand {
        command,
        _profile_root: profile_root,
        profile,
    }
}

fn configure_test_home(command: &mut Command, profile: &Path) {
    let home = test_home(profile);
    std::fs::create_dir_all(&home).expect("create isolated machine-user home");
    command
        .env("HOME", &home)
        .env("USERPROFILE", home)
        .env_remove("HAIDER_RUNTIME_DIR")
        .env_remove("XDG_RUNTIME_DIR");
}

fn test_home(profile: &Path) -> PathBuf {
    profile.parent().unwrap_or(profile).join("machine-home")
}

impl Drop for HaiderCommand {
    fn drop(&mut self) {
        let _ = terminate_daemon_checked(&self.profile);
    }
}

fn ensure_haiderd_present() {
    // Integration tests must not recursively enter Cargo while their parent
    // `cargo test` is holding build/artifact state. Besides being unbounded
    // fixture work, that can deadlock the first Windows test at this shared
    // helper and park every concurrent caller behind a process-local Once.
    // The gate prebuilds the workspace and then exports an explicit proof;
    // focused invocations must do the same. Existence alone is insufficient
    // because a persistent target directory may contain a stale sibling.
    assert_eq!(
        std::env::var(PREBUILT_DAEMON_ENV).as_deref(),
        Ok("1"),
        "CLI subprocess fixtures require a fresh sibling; run \
         `cargo build -p haider-daemond --bin haiderd` first, then set \
         {PREBUILT_DAEMON_ENV}=1 for the test command"
    );
    let sibling = PathBuf::from(env!("CARGO_BIN_EXE_haider"))
        .parent()
        .expect("haider binary parent")
        .join(format!("haiderd{}", std::env::consts::EXE_SUFFIX));
    let payload = sibling.with_file_name(format!("haider-tui{}", std::env::consts::EXE_SUFFIX));
    assert!(
        payload.is_file(),
        "haider-tui sibling missing at {}; prebuild haider-tui-exe",
        payload.display()
    );
    assert!(
        sibling.is_file(),
        "haiderd sibling missing at {}; prebuild with `cargo build -p haider-daemond --bin haiderd`",
        sibling.display()
    );
}

fn daemon_pid(profile: &Path) -> Option<u32> {
    std::fs::read_to_string(profile.join("lock.owner"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("pid="))?
        .trim()
        .parse()
        .ok()
}

// Required post-launcher identity comes from a live reply. The diagnostic
// file above is only a best-effort cleanup/startup or absence observation.
fn live_daemon_pid(profile: &Path) -> u32 {
    let mut command = Command::new(env!("CARGO_BIN_EXE_haider"));
    configure_test_home(&mut command, profile);
    let output = command
        .args(["status", "--json", "--no-spawn"])
        .env("HAIDER_PROFILE_DIR", profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1")
        .output()
        .expect("query live daemon identity");
    status_daemon_pid(&output)
}

fn status_daemon_pid(output: &std::process::Output) -> u32 {
    assert!(
        output.status.success(),
        "live status failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let status: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("live status JSON");
    status["daemon"]["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid != 0)
        .expect("status reply carries daemon PID")
}

fn terminate_daemon_checked(profile: &Path) -> std::io::Result<()> {
    let pid = daemon_pid(profile).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "daemon PID is missing from {}",
                profile.join("lock.owner").display()
            ),
        )
    })?;
    terminate_daemon_pid_checked(pid)
}

fn terminate_daemon_pid_checked(pid: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let status = Command::new("kill")
            .arg(pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(std::io::Error::other(format!(
                "kill reported {status} for daemon {pid}"
            )));
        }
    }
    #[cfg(windows)]
    haider_platform::kill_process_tree(pid, true)?;
    Ok(())
}

fn assert_terminal_jsonl_error(output: &std::process::Output) -> Vec<serde_json::Value> {
    assert!(
        !output.status.success(),
        "expected nonzero exit; stdout: {}; stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.ends_with(b"\n"), "JSONL must end with LF");
    let values = String::from_utf8(output.stdout.clone())
        .expect("JSONL stdout is UTF-8")
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("every stdout line is one JSON object"))
        .collect::<Vec<serde_json::Value>>();
    assert!(
        values.iter().all(serde_json::Value::is_object),
        "every nonempty JSONL line must be an object"
    );
    let terminal = values.last().expect("terminal JSONL record");
    assert_eq!(terminal["event"], "error");
    assert_eq!(terminal["stage"], "bootstrap");
    assert!(terminal["outcome"].as_str().is_some());
    assert!(terminal["error"]["code"].as_str().is_some());
    assert!(terminal["error"]["message"].as_str().is_some());
    assert!(terminal["error"]["retryable"].as_bool().is_some());
    values
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(target_os = "linux")]
fn staged_process_thread_count(pid: u32) -> io::Result<Option<usize>> {
    std::fs::read_dir(format!("/proc/{pid}/task"))?
        .try_fold(0_usize, |count, entry| {
            entry.map(|_| count.saturating_add(1))
        })
        .map(Some)
}

#[cfg(target_os = "macos")]
fn staged_process_thread_count(pid: u32) -> io::Result<Option<usize>> {
    let output = match Command::new("/bin/ps")
        .args(["-M", "-p", &pid.to_string(), "-o", "pid="])
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Ok(None),
        Err(error) => return Err(error),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr
            .to_ascii_lowercase()
            .contains("operation not permitted")
        {
            return Ok(None);
        }
        return Err(io::Error::other(format!(
            "ps thread probe failed with {}: {stderr}",
            output.status
        )));
    }
    // macOS `ps -M` emits one process summary row before its per-thread rows.
    // Exclude that summary so this matches Linux `/proc/<pid>/task` semantics.
    Ok(Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .skip(1)
            .count(),
    ))
}

#[cfg(unix)]
fn wait_for_profile_lock(profile: &Path, should_be_free: bool) {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(profile.join("lock"))
        .expect("profile lock file");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match lock.try_lock() {
            Ok(()) if should_be_free => {
                lock.unlock().expect("release profile lock probe");
                return;
            }
            Ok(()) => {
                lock.unlock()
                    .expect("release unexpected profile lock probe");
                panic!("incumbent profile lock was unexpectedly free");
            }
            Err(TryLockError::WouldBlock) if !should_be_free => return,
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => panic!("profile lock proof failed: {error}"),
        }
        assert!(Instant::now() < deadline, "profile lock release deadline");
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
fn configure_isolated_runtime(command: &mut HaiderCommand) -> PathBuf {
    let mut environment = haider_client::ProfileEnv::capture();
    environment.profile_dir = Some(command.profile.clone());
    let home = test_home(&command.profile);
    environment.home = Some(home.clone());
    environment.user_profile = Some(home);
    environment.runtime_dir = None;
    environment.xdg_runtime_dir = None;
    haider_client::resolve_profile(&environment)
        .expect("resolve profile identity")
        .endpoint_path
}

fn read_http_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
    // A nonblocking listener may yield a nonblocking accepted socket on some
    // platforms. Request fixtures need a bounded blocking read, not a race
    // with the client's first write.
    stream
        .set_nonblocking(false)
        .expect("blocking proxy request reads");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("request read timeout");
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 4096];
    let mut expected = None;
    loop {
        let read = stream.read(&mut chunk).expect("read proxy request");
        assert!(read > 0, "proxy request closed before headers/body");
        bytes.extend_from_slice(&chunk[..read]);
        if expected.is_none()
            && let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n")
        {
            let header_end = header_end + 4;
            let headers = String::from_utf8_lossy(&bytes[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().expect("content length"))
                })
                .unwrap_or(0);
            expected = Some((header_end, header_end + content_length));
        }
        if expected.is_some_and(|(_, total)| bytes.len() >= total) {
            break;
        }
    }
    let (header_end, total) = expected.expect("complete request headers");
    let request_line = String::from_utf8_lossy(&bytes[..header_end])
        .lines()
        .next()
        .expect("request line")
        .to_owned();
    (request_line, bytes[header_end..total].to_vec())
}

fn write_http_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    )
    .expect("write response headers");
    stream.write_all(body).expect("write response body");
    stream.flush().expect("flush response");
}

fn spawn_compatible_proxy(
    catalog: Option<&'static [u8]>,
) -> (
    String,
    std::sync::mpsc::Receiver<serde_json::Value>,
    Arc<AtomicUsize>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind compatible proxy");
    let origin = format!(
        "http://{}/v1",
        listener.local_addr().expect("proxy address")
    );
    let (captured, receiver) = std::sync::mpsc::channel();
    let model_list_requests = Arc::new(AtomicUsize::new(0));
    let observed_model_list_requests = Arc::clone(&model_list_requests);
    let task = thread::spawn(move || {
        for incoming in listener.incoming() {
            let mut stream = incoming.expect("accept proxy request");
            let (request_line, body) = read_http_request(&mut stream);
            if request_line.starts_with("POST ") && request_line.contains("/chat/completions") {
                let value = serde_json::from_slice(&body).expect("chat request JSON");
                captured.send(value).expect("capture chat request");
                let sse = concat!(
                    "data: {\"id\":\"chatcmpl-bench\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"chatcmpl-bench\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: {\"id\":\"chatcmpl-bench\",\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n",
                    "data: [DONE]\n\n"
                );
                write_http_response(&mut stream, "200 OK", "text/event-stream", sse.as_bytes());
                return;
            }
            if request_line.contains("/models") {
                observed_model_list_requests.fetch_add(1, Ordering::SeqCst);
                match catalog {
                    Some(body) => {
                        write_http_response(&mut stream, "200 OK", "application/json", body)
                    }
                    None => write_http_response(
                        &mut stream,
                        "404 Not Found",
                        "application/json",
                        br#"{"error":"no catalog"}"#,
                    ),
                }
            } else {
                write_http_response(&mut stream, "200 OK", "application/json", b"{}");
            }
        }
    });
    (origin, receiver, model_list_requests, task)
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum CredentialCatalogMode {
    Fabricated,
    Current,
    HeldCurrent,
    HeldNotFound,
    NotFound,
}

#[cfg(unix)]
impl CredentialCatalogMode {
    const fn value(self) -> usize {
        match self {
            Self::Fabricated => 0,
            Self::Current => 1,
            Self::HeldCurrent => 2,
            Self::HeldNotFound => 3,
            Self::NotFound => 4,
        }
    }

    const fn from_value(value: usize) -> Self {
        match value {
            0 => Self::Fabricated,
            1 => Self::Current,
            2 => Self::HeldCurrent,
            3 => Self::HeldNotFound,
            _ => Self::NotFound,
        }
    }
}

/// Mutable recording endpoint for the credential-triggered catalog law. The
/// held modes prove the account process exits before discovery is released;
/// the request counter proves two overlapping replacements share one flight.
#[cfg(unix)]
struct CredentialCatalogProxy {
    origin: String,
    mode: Arc<AtomicUsize>,
    model_requests: Arc<AtomicUsize>,
    held_started: std::sync::mpsc::Receiver<()>,
    held_release: Arc<AtomicUsize>,
    chats: std::sync::mpsc::Receiver<serde_json::Value>,
    stop: Arc<AtomicBool>,
    task: Option<thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl CredentialCatalogProxy {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind credential catalog proxy");
        listener
            .set_nonblocking(true)
            .expect("nonblocking credential catalog proxy");
        let origin = format!(
            "http://{}/v1",
            listener.local_addr().expect("credential proxy address")
        );
        let mode = Arc::new(AtomicUsize::new(CredentialCatalogMode::Fabricated.value()));
        let model_requests = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (held_started_tx, held_started) = std::sync::mpsc::channel();
        let held_release = Arc::new(AtomicUsize::new(0));
        let (chat_tx, chats) = std::sync::mpsc::channel();
        let observed_mode = Arc::clone(&mode);
        let observed_requests = Arc::clone(&model_requests);
        let observed_release = Arc::clone(&held_release);
        let observed_stop = Arc::clone(&stop);
        let task = thread::spawn(move || {
            while !observed_stop.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(incoming) => incoming,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("credential proxy accept failed: {error}"),
                };
                let (request_line, body) = read_http_request(&mut stream);
                if request_line.starts_with("POST ") && request_line.contains("/chat/completions") {
                    chat_tx
                        .send(serde_json::from_slice(&body).expect("chat request JSON"))
                        .expect("capture production adapter request");
                    let sse = concat!(
                        "data: {\"id\":\"chatcmpl-catalog\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"catalog turn ok\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"chatcmpl-catalog\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"id\":\"chatcmpl-catalog\",\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    write_http_response(&mut stream, "200 OK", "text/event-stream", sse.as_bytes());
                    continue;
                }
                if request_line.contains("/models") {
                    observed_requests.fetch_add(1, Ordering::SeqCst);
                    let mode =
                        CredentialCatalogMode::from_value(observed_mode.load(Ordering::SeqCst));
                    if matches!(
                        mode,
                        CredentialCatalogMode::HeldCurrent | CredentialCatalogMode::HeldNotFound
                    ) {
                        let release_generation = observed_release.load(Ordering::SeqCst);
                        held_started_tx.send(()).expect("publish held request");
                        // A held request ends only on explicit release/teardown.
                        // Auto-release would hide a blocking discovery regression.
                        while observed_release.load(Ordering::SeqCst) == release_generation
                            && !observed_stop.load(Ordering::SeqCst)
                        {
                            thread::sleep(Duration::from_millis(5));
                        }
                    }
                    match mode {
                        CredentialCatalogMode::Fabricated => write_http_response(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            br#"{"object":"list","data":[{"id":"fabricated-old","object":"model"}]}"#,
                        ),
                        CredentialCatalogMode::Current | CredentialCatalogMode::HeldCurrent => {
                            write_http_response(
                                &mut stream,
                                "200 OK",
                                "application/json",
                                br#"{"object":"list","data":[{"id":"real-current","object":"model"}]}"#,
                            )
                        }
                        CredentialCatalogMode::HeldNotFound
                        | CredentialCatalogMode::NotFound => write_http_response(
                            &mut stream,
                            "404 Not Found",
                            "application/json",
                            br#"{"error":"catalog unavailable"}"#,
                        ),
                    }
                } else {
                    write_http_response(&mut stream, "200 OK", "application/json", b"{}");
                }
            }
        });
        Self {
            origin,
            mode,
            model_requests,
            held_started,
            held_release,
            chats,
            stop,
            task: Some(task),
        }
    }

    fn set_mode(&self, mode: CredentialCatalogMode) {
        self.mode.store(mode.value(), Ordering::SeqCst);
    }

    fn release_held(&self) {
        self.held_release.fetch_add(1, Ordering::SeqCst);
    }
}

#[cfg(unix)]
impl Drop for CredentialCatalogProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.release_held();
        if let Some(task) = self.task.take() {
            task.join().expect("credential catalog proxy joins");
        }
    }
}

#[cfg(unix)]
fn attached_haider(profile: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_haider"));
    configure_test_home(&mut command, profile);
    command
        .current_dir(profile.parent().expect("profile parent").join("workspace"))
        .env("HAIDER_PROFILE_DIR", profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1")
        .env("HAIDER_NO_UPDATE_CHECK", "1")
        .env_remove("HAIDER_TEST_FAKE_PROVIDER");
    command
}

#[cfg(unix)]
fn spawn_keyed_account_command(
    profile: &Path,
    operation: &str,
    alias: &str,
    origin: Option<&str>,
    key: &str,
) -> std::process::Child {
    let mut command = attached_haider(profile);
    command.args(["account", operation, alias]);
    if let Some(origin) = origin {
        command.args(["--base-url", origin]);
    }
    command
        .args(["--api-key-stdin", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn keyed account command");
    child
        .stdin
        .take()
        .expect("account stdin")
        .write_all(key.as_bytes())
        .expect("write fixture key");
    child
}

#[cfg(unix)]
fn wait_for_child_exit(child: &mut std::process::Child, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if child.try_wait().expect("poll account child").is_some() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn attached_json(profile: &Path, args: &[&str]) -> serde_json::Value {
    let output = attached_haider(profile)
        .args(args)
        .output()
        .expect("attached JSON command exits");
    assert!(
        output.status.success(),
        "attached command {args:?} failed; stdout: {}; stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("attached command JSON")
}

#[cfg(unix)]
fn provider_snapshot_json(profile: &Path, provider: &str) -> serde_json::Value {
    let document = attached_json(profile, &["provider", "list", "--json"]);
    document["providers"]
        .as_array()
        .expect("provider rows")
        .iter()
        .find(|row| row["provider"] == provider)
        .unwrap_or_else(|| panic!("provider {provider} is absent from {document}"))
        .clone()
}

#[cfg(unix)]
fn wait_for_provider_snapshot(
    profile: &Path,
    provider: &str,
    ready: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let row = provider_snapshot_json(profile, provider);
        if ready(&row) {
            return row;
        }
        assert!(
            Instant::now() < deadline,
            "provider {provider} did not reach the expected state; last row: {row}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// End-to-end credential/catalog law through the real CLI, daemon actor,
/// durable vault/store, production compatible adapter, and recording HTTP
/// endpoint. MUTATION CHECK: restoring synchronous configure/login discovery
/// blocks the held 404 add; dropping the post-commit edge leaves a custom
/// provider NeverFetched;
/// dropping per-provider dedupe opens a second held `/models` request.
#[cfg(unix)]
#[test]
fn credential_add_enqueues_one_nonblocking_catalog_flight_on_the_running_daemon() {
    let mut owner = haider();
    owner
        .env_remove("HAIDER_TEST_FAKE_PROVIDER")
        // This regression exercises automatic catalog discovery, while the
        // shared CLI fixture disables all automatic discovery by default.
        .env_remove("HAIDER_DISCOVERY_DISABLED")
        .env("HAIDER_NO_UPDATE_CHECK", "1");
    let initial = owner
        .args(["provider", "list", "--json"])
        .output()
        .expect("initial provider snapshot exits");
    assert!(
        initial.status.success(),
        "initial snapshot failed: {}",
        String::from_utf8_lossy(&initial.stderr)
    );
    let initial: serde_json::Value =
        serde_json::from_slice(&initial.stdout).expect("initial provider JSON");
    let haider_code = initial["providers"]
        .as_array()
        .expect("initial provider rows")
        .iter()
        .find(|row| row["provider"] == "haider-code")
        .expect("Haider Code provider row");
    assert_eq!(haider_code["inventory"]["state"], "static");
    assert!(
        haider_code["model_details"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["source"] == "static")),
        "the initial subscription catalog is published: {haider_code}"
    );
    let daemon = live_daemon_pid(&owner.profile);
    let proxy = CredentialCatalogProxy::start();

    // A held request that eventually 404s cannot sit on the mutation path.
    // The credential response must land while the catalog socket is held.
    proxy.set_mode(CredentialCatalogMode::HeldNotFound);
    let slow_started_at = Instant::now();
    let mut slow_add = spawn_keyed_account_command(
        &owner.profile,
        "add",
        "catalog-failure",
        Some(&proxy.origin),
        "fixture-slow-key",
    );
    proxy
        .held_started
        .recv_timeout(haider_platform::TEST_WAIT_TIMEOUT)
        .expect("slow catalog request starts");
    let exited_before_release =
        wait_for_child_exit(&mut slow_add, haider_platform::TEST_WAIT_TIMEOUT);
    proxy.release_held();
    // The old path issues an unauthenticated endpoint probe before its
    // authenticated discovery. Release that second request too so the red
    // proof exits promptly instead of consuming the server's safety timeout.
    if proxy
        .held_started
        .recv_timeout(Duration::from_millis(300))
        .is_ok()
    {
        proxy.release_held();
    }
    let slow_output = slow_add.wait_with_output().expect("slow add exits");
    assert!(
        exited_before_release,
        "credential add waited for discovery; elapsed={:?}; stdout: {}; stderr: {}",
        slow_started_at.elapsed(),
        String::from_utf8_lossy(&slow_output.stdout),
        String::from_utf8_lossy(&slow_output.stderr)
    );
    assert!(
        slow_output.status.success(),
        "404 discovery failed credential add; stdout: {}; stderr: {}",
        String::from_utf8_lossy(&slow_output.stdout),
        String::from_utf8_lossy(&slow_output.stderr)
    );
    let uncertain = wait_for_provider_snapshot(&owner.profile, "catalog-failure", |row| {
        row["inventory"]["state"] == "configured"
            && row["availability_reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("404"))
    });
    assert_eq!(uncertain["availability"], "available");
    assert!(uncertain["models"].as_array().is_some_and(Vec::is_empty));
    assert!(
        uncertain["availability_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("404")),
        "failure reason is not published: {uncertain}"
    );
    let accounts = attached_json(&owner.profile, &["account", "list", "--json"]);
    assert!(
        accounts["accounts"]
            .as_array()
            .expect("account rows")
            .iter()
            .any(|account| account["alias"] == "catalog-failure")
    );
    assert_eq!(live_daemon_pid(&owner.profile), daemon);

    // Start the second case with a deliberately fabricated catalog, then
    // replace the credential while the endpoint 404s. A different key is a
    // different account identity (973 account-scoped catalogs): the previous
    // key's rows are cleared at the commit and never reappear as Stale.
    proxy.set_mode(CredentialCatalogMode::Fabricated);
    let fabricated_before = proxy.model_requests.load(Ordering::SeqCst);
    let fabricated = spawn_keyed_account_command(
        &owner.profile,
        "add",
        "catalog-main",
        Some(&proxy.origin),
        "fixture-main-key",
    )
    .wait_with_output()
    .expect("fabricated add exits");
    assert!(
        fabricated.status.success(),
        "fabricated setup add failed: {}",
        String::from_utf8_lossy(&fabricated.stderr)
    );
    let fabricated_row = wait_for_provider_snapshot(&owner.profile, "catalog-main", |row| {
        row["inventory"]["state"] == "fetched"
            && row["models"]
                .as_array()
                .is_some_and(|models| models.iter().any(|model| model == "fabricated-old"))
    });
    assert_eq!(fabricated_row["availability"], "available");
    assert_eq!(
        proxy.model_requests.load(Ordering::SeqCst),
        fabricated_before + 1,
        "credential commit must enqueue one discovery, not a configure probe plus refresh"
    );

    proxy.set_mode(CredentialCatalogMode::NotFound);
    let stale = spawn_keyed_account_command(
        &owner.profile,
        "update",
        "catalog-main",
        None,
        "fixture-replacement-key",
    )
    .wait_with_output()
    .expect("404 replacement exits");
    assert!(
        stale.status.success(),
        "404 discovery failed replacement; stdout: {}; stderr: {}",
        String::from_utf8_lossy(&stale.stdout),
        String::from_utf8_lossy(&stale.stderr)
    );
    let failed_row = wait_for_provider_snapshot(&owner.profile, "catalog-main", |row| {
        row["inventory"]["state"] == "configured"
            && row["availability_reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("404"))
    });
    assert_eq!(failed_row["availability"], "available");
    assert!(
        failed_row["availability_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("404"))
    );
    assert!(
        failed_row["models"].as_array().is_some_and(Vec::is_empty),
        "the replaced key's catalog must not survive as Stale: {failed_row}"
    );

    // Hold the corrected catalog in flight, replace the same credential a
    // second time through another real client, and prove both mutations exit
    // while only one per-provider discovery is open.
    proxy.set_mode(CredentialCatalogMode::HeldCurrent);
    let concurrent_before = proxy.model_requests.load(Ordering::SeqCst);
    let mut first = spawn_keyed_account_command(
        &owner.profile,
        "update",
        "catalog-main",
        None,
        "fixture-concurrent-key",
    );
    if proxy
        .held_started
        .recv_timeout(haider_platform::TEST_WAIT_TIMEOUT)
        .is_err()
    {
        let output = first.wait_with_output().expect("first replacement output");
        panic!(
            "corrected catalog flight did not start; update exit {:?}; stdout: {}; stderr: {}; row: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            provider_snapshot_json(&owner.profile, "catalog-main")
        );
    }
    assert!(
        wait_for_child_exit(&mut first, haider_platform::TEST_WAIT_TIMEOUT),
        "first replacement waited for its catalog flight"
    );
    let mut second = spawn_keyed_account_command(
        &owner.profile,
        "update",
        "catalog-main",
        None,
        "fixture-concurrent-key",
    );
    assert!(
        wait_for_child_exit(&mut second, haider_platform::TEST_WAIT_TIMEOUT),
        "concurrent replacement waited for another credential's catalog flight"
    );
    assert_eq!(
        proxy.model_requests.load(Ordering::SeqCst),
        concurrent_before + 1,
        "overlapping credential adds opened more than one discovery flight"
    );
    let first = first.wait_with_output().expect("first replacement output");
    let second = second
        .wait_with_output()
        .expect("second replacement output");
    assert!(first.status.success(), "first replacement failed");
    assert!(second.status.success(), "second replacement failed");
    proxy.release_held();
    let current = wait_for_provider_snapshot(&owner.profile, "catalog-main", |row| {
        row["inventory"]["state"] == "fetched"
            && row["models"]
                .as_array()
                .is_some_and(|models| models.iter().any(|model| model == "real-current"))
    });
    assert_eq!(current["availability"], "available");
    assert_eq!(
        proxy.model_requests.load(Ordering::SeqCst),
        concurrent_before + 1,
        "a duplicate discovery started after the shared flight completed"
    );
    assert_eq!(live_daemon_pid(&owner.profile), daemon);

    // The discovered id is selectable immediately and the next turn uses the
    // production OpenAI-compatible adapter, not HAIDER_TEST_FAKE_PROVIDER.
    proxy.set_mode(CredentialCatalogMode::Current);
    let turn = attached_haider(&owner.profile)
        .args([
            "run",
            "--provider",
            "catalog-main",
            "--model",
            "real-current",
            "--jsonl",
            "use the discovered catalog",
        ])
        .output()
        .expect("production adapter turn exits");
    assert!(
        turn.status.success(),
        "production adapter turn failed; stdout: {}; stderr: {}",
        String::from_utf8_lossy(&turn.stdout),
        String::from_utf8_lossy(&turn.stderr)
    );
    let envelopes = parse_jsonl(&turn.stdout);
    assert_eq!(
        envelopes.last().map(typed),
        Some(Some(EventPayload::RunState(RunState::Done)))
    );
    assert!(envelopes.iter().any(|envelope| matches!(
        typed(envelope),
        Some(EventPayload::Item(ItemEvent::Completed {
            item: TurnItem::AgentMessage { ref text },
            ..
        })) if text.to_owned_string() == "catalog turn ok"
    )));
    let request = proxy
        .chats
        .recv_timeout(haider_platform::TEST_WAIT_TIMEOUT)
        .expect("production adapter HTTP request");
    assert_eq!(request["model"], "real-current");
    assert_eq!(live_daemon_pid(&owner.profile), daemon);
}

fn run_custom_model_wire_case(
    profile_default: &str,
    explicit_model: Option<&str>,
    cached_models: &[&str],
    catalog: Option<&'static [u8]>,
) -> (serde_json::Value, usize) {
    let mut command = haider();
    // This case exercises the REAL OpenAI-compatible HTTP path against a fake
    // proxy to capture the wire model. The default fake-provider script the
    // `haider()` helper installs would short-circuit the turn and never emit a
    // `/chat/completions` request, so it must be removed for this one case.
    command.env_remove("HAIDER_TEST_FAKE_PROVIDER");
    #[cfg(unix)]
    let _endpoint = configure_isolated_runtime(&mut command);
    let (origin, captured, model_list_requests, proxy) = spawn_compatible_proxy(catalog);
    std::fs::create_dir_all(&command.profile).expect("profile directory");
    std::fs::write(
        command.profile.join("config.json"),
        serde_json::to_vec(&serde_json::json!({"default_model": profile_default}))
            .expect("profile config JSON"),
    )
    .expect("profile config");
    std::fs::write(
        command.profile.join("providers.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "providers": [{
                "provider_id": "bench-proxy",
                "display_name": "Bench Proxy",
                "api_family": "openai_chat_completions",
                "base_url": origin,
                "enabled": true,
                "auth_requirement": "none",
                "configured_models": ["deepseek-v4-flash"],
                "default_model": null,
                "promotion_model": null,
                "provenance": "custom"
            }],
            "fallback_chain": []
        }))
        .expect("providers JSON"),
    )
    .expect("providers registry");
    let discovered = cached_models
        .iter()
        .map(|slug| haider_provider::DiscoveredModel {
            slug: (*slug).to_owned(),
            display_name: (*slug).to_owned(),
            context_window: None,
            max_output_tokens: None,
            description: None,
            default_effort: None,
            supported_efforts: Vec::new(),
            visible: true,
            priority: None,
            use_responses_lite: None,
            extensions: None,
        })
        .collect::<Vec<_>>();
    {
        let store = haider_store::Store::open(&command.profile).expect("seed provider cache");
        store
            .put_provider_models(
                "bench-proxy",
                &serde_json::to_string(&discovered).expect("catalog cache JSON"),
                None,
                1,
            )
            .expect("put provider cache");
    }
    if catalog.is_none() {
        // An explicit refresh is the only listing request in this control.
        // Its real 404 must not turn cached/configured uncertainty into refusal.
        let mut refresh = Command::new(command.get_program());
        if let Some(cwd) = command.get_current_dir() {
            refresh.current_dir(cwd);
        }
        for (name, value) in command.get_envs() {
            if let Some(value) = value {
                refresh.env(name, value);
            } else {
                refresh.env_remove(name);
            }
        }
        let output = refresh
            .args(["models", "--refresh", "bench-proxy", "--json"])
            .output()
            .expect("explicit catalog refresh");
        assert!(
            output.status.success(),
            "refresh: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let document: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("refresh JSON");
        let provider = document["providers"]
            .as_array()
            .expect("provider rows")
            .iter()
            .find(|row| row["provider"] == "bench-proxy")
            .expect("proxy row");
        assert_eq!(provider["availability"], "available");
        assert!(
            provider["availability_reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("404")),
            "{provider}"
        );
        assert!(matches!(
            captured.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
    }
    let mut args = vec!["run", "--provider", "bench-proxy", "--jsonl", "wire model"];
    if let Some(model) = explicit_model {
        args.splice(3..3, ["--model", model]);
    }
    let output = command.args(args).output().expect("custom model run exits");
    assert!(
        output.status.success(),
        "stderr: {}; stdout: {}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    let request = captured
        .recv_timeout(Duration::from_secs(10))
        .expect("captured chat request");
    proxy.join().expect("proxy joins");
    (request, model_list_requests.load(Ordering::SeqCst))
}

#[cfg(unix)]
const EXEC_WRITE_COMMAND: &str = "printf ok > exec-created.txt";

// T4 made absolute System32 PowerShell the Windows interpreter for BOTH
// user `!` commands and the exec tool (the shell_command pin in
// haider-tools), so fixtures speak PowerShell, not cmd.
#[cfg(windows)]
const EXEC_WRITE_COMMAND: &str = "[IO.File]::WriteAllText('exec-created.txt','ok')";

const REPLAY_RELEASE_POLL: Duration = Duration::from_millis(20);

fn replay_background_command() -> String {
    #[cfg(not(windows))]
    {
        format!(
            "while [ ! -f replay-release ]; do sleep {}; done",
            REPLAY_RELEASE_POLL.as_secs_f64()
        )
    }
    #[cfg(windows)]
    {
        // Test-Path/Start-Sleep import modules on first use. This fixture
        // needs only a file gate; pin the absence of that cold-start work.
        format!(
            "$PSModuleAutoLoadingPreference='None';\
             while (-not [IO.File]::Exists('replay-release')) {{ [Threading.Thread]::Sleep({}) }}",
            REPLAY_RELEASE_POLL.as_millis()
        )
    }
}

fn replay_task_completion_budget() -> Duration {
    // BudgetSum: inbox PowerShell's existing 30s cold-start policy
    // (daemond/tests/support/mod.rs), or the Unix shell's 5s startup policy
    // (daemon/src/hooks_tests.rs), then the release poll, supervisor TERM
    // grace + pipe drain (+ Windows fallback reap), one final workspace receipt
    // (tools/workspace_receipt.rs),
    // and this fixture's existing 10s journal/scheduling allowance.
    // The observer also connects/handshakes and issues one session.attach RPC.
    // A background process has NO foreground wall_timeout to add here.
    let shell_start = Duration::from_secs(if cfg!(windows) { 30 } else { 5 });
    let workspace_receipt = Duration::from_millis(500);
    let journal_observation = Duration::from_secs(10);
    let client = haider_client::ClientConfig::default();
    shell_start
        + REPLAY_RELEASE_POLL
        + haider_tools::BACKGROUND_KILL_GRACE * if cfg!(windows) { 3 } else { 2 }
        + workspace_receipt
        + journal_observation
        + client.handshake_timeout
        + client.request_timeout
}

fn await_replay_task_completion(
    profile: &Path,
    session_id: &str,
    run_id: &str,
    task_id: &str,
    terminal_seq: u64,
) {
    let mut environment = haider_client::ProfileEnv::capture();
    environment.profile_dir = Some(profile.to_path_buf());
    environment.home = Some(test_home(profile));
    environment.user_profile = environment.home.clone();
    environment.runtime_dir = None;
    environment.xdg_runtime_dir = None;
    let profile = haider_client::resolve_profile(&environment).expect("observer profile");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("task observation runtime");
    runtime.block_on(async {
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        // The long-lived production observer services keepalives and replays
        // every suffix fact. A 20-event session summary is not a completion
        // barrier, and repeatedly spawning the CLI adds unbudgeted OS work.
        let observation = haider_client::observe_stream_session_after(
            &profile,
            false,
            SessionId::new(session_id),
            true,
            sender,
            terminal_seq,
        );
        tokio::pin!(observation);
        let budget = replay_task_completion_budget();
        let started = Instant::now();
        let mut last_seq = terminal_seq;
        let mut progress = Vec::new();
        let result = tokio::time::timeout(budget, async {
            loop {
                tokio::select! {
                    result = &mut observation => {
                        return Err(format!("event observer stopped: {result:?}"));
                    }
                    event = events.recv() => {
                        let Some(event) = event else {
                            return Err("event channel closed".to_owned());
                        };
                        last_seq = event.seq;
                        progress.push(format!("seq {}: {}", event.seq, event.payload));
                        if event.run_id.as_ref().map(RunId::as_str) != Some(run_id) {
                            continue;
                        }
                        if let Some(TaskEventPayload::TaskCompleted(completed)) =
                            TaskEventPayload::from_payload_value(&event.payload)
                            && completed.task.as_str() == task_id
                        {
                            assert!(event.seq > terminal_seq, "task fact must follow run terminal");
                            assert_eq!(
                                completed.state,
                                TaskTerminalState::Completed { exit_code: Some(0) },
                                "late task reached an unsuccessful terminal: {completed:?}"
                            );
                            eprintln!(
                                "replay task {task_id}: terminal_seq={terminal_seq}; \
                                 completion_seq={}; elapsed={:?}; terminal={completed:?}",
                                event.seq, started.elapsed()
                            );
                            return Ok(());
                        }
                    }
                }
            }
        }).await;
        assert!(
            matches!(result, Ok(Ok(()))),
            "late task {task_id} in run {run_id} did not complete: {result:?}; \
             budget={budget:?}; elapsed={:?}; run_terminal_seq={terminal_seq}; \
             last_seq={last_seq}; last observed task state=running (no matching terminal fact received); \
             observed suffix:\n{}",
            started.elapsed(), progress.join("\n")
        );
    });
}

#[test]
fn version_prints_workspace_version() {
    let out = haider().arg("--version").output().expect("binary runs");
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).expect("utf8");
    assert_eq!(text.trim(), format!("haider {}", env!("CARGO_PKG_VERSION")));
}

#[test]
fn self_test_reports_ok_json() {
    let out = haider().arg("self-test").output().expect("binary runs");
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).expect("utf8");
    assert!(text.contains(r#""schema":"haider.selftest.v0""#));
    assert!(text.contains(r#""ok":true"#));
    assert!(text.contains("link:haider-protocol"));
    assert!(text.contains("link:haider-tui"));
    assert!(text.contains("fake-provider-turn"));
}

#[test]
fn unknown_command_exits_2() {
    let out = haider().arg("frobnicate").output().expect("binary runs");
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn account_parser_pins_list_and_remove_grammar() {
    assert_eq!(
        parse_account_command(&["list".into()]),
        Ok(AccountCommand::List { json: false })
    );
    assert_eq!(
        parse_account_command(&["list".into(), "--json".into()]),
        Ok(AccountCommand::List { json: true })
    );
    assert_eq!(
        parse_account_command(&["remove".into(), "probe".into()]),
        Ok(AccountCommand::Remove {
            alias: "probe".into(),
            confirm: false,
        })
    );
    assert_eq!(
        parse_account_command(&["remove".into(), "probe".into(), "--confirm".into()]),
        Ok(AccountCommand::Remove {
            alias: "probe".into(),
            confirm: true,
        })
    );
    assert!(parse_account_command(&["list".into(), "--yaml".into()]).is_err());
    assert!(parse_account_command(&["remove".into(), "--confirm".into()]).is_err());
}

/// MUTATION CHECK: let parse failure bypass the typed account envelope or
/// fall through to daemon startup. Expected failure: stdout is not the
/// actionable invalid_argument document below, or daemon state appears.
#[test]
fn account_add_without_auth_refuses_with_typed_actionable_hint() {
    let mut command = haider();
    let output = command
        .args([
            "account",
            "add",
            "router",
            "--base-url",
            "http://127.0.0.1:8080",
            "--json",
        ])
        .output()
        .expect("missing-auth account add runs");

    assert_eq!(output.status.code(), Some(i32::from(EX_USAGE)));
    assert!(
        output.stderr.is_empty(),
        "JSON errors belong on stdout only"
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("typed JSON");
    assert_eq!(value["schema"], "haider.account.error.v1");
    assert_eq!(value["code"], "invalid_argument");
    assert_eq!(value["retryable"], false);
    let message = value["message"].as_str().expect("error message");
    assert!(message.contains("--api-key-env <VAR>"));
    assert!(message.contains("--api-key-stdin"));
    assert!(message.contains("--no-auth"));
    assert!(
        !command.profile.join("haiderd.pid").exists(),
        "typed usage refusal must happen before daemon startup"
    );
}

fn seed_cli_account(command: &mut HaiderCommand, alias: &str) -> Vec<u8> {
    let runtime_dir = command._profile_root.path().to_path_buf();
    command
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env("TMPDIR", runtime_dir);
    let descriptors = vec![haider_protocol::credential::CredentialDescriptor {
        incarnation: 0,
        credential_digest: None,
        alias: haider_protocol::ids::CredentialAlias::new(alias),
        provider: "anthropic".into(),
        base_url: Some("https://SECRET-ENDPOINT.invalid/TOKEN-SENTINEL".into()),
        auth_method: haider_protocol::credential::AuthMethod::ApiKey,
        identity: "SECRET-IDENTITY-SENTINEL".into(),
        status: haider_protocol::credential::CredentialStatus::NeedsAttention {
            reason: haider_protocol::credential::CredentialAttentionReason::KeychainMissing,
        },
        active: true,
        label: Some("SECRET-LABEL-SENTINEL".into()),
        account_identity: None,
        created_at_ms: None,
    }];
    let mut bytes = serde_json::to_vec_pretty(&descriptors).expect("account fixture JSON");
    bytes.push(b'\n');
    std::fs::create_dir_all(&command.profile).expect("profile directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&command.profile, std::fs::Permissions::from_mode(0o700))
            .expect("secure profile permissions");
    }
    let accounts = command.profile.join("accounts.json");
    std::fs::write(&accounts, &bytes).expect("seed accounts");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&accounts, std::fs::Permissions::from_mode(0o600))
            .expect("secure accounts permissions");
    }
    bytes
}

fn daemon_logs(profile: &Path) -> String {
    let directory = profile.join("daemon-logs");
    let Ok(entries) = std::fs::read_dir(directory) else {
        return "<no daemon log>".into();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(unix)]
fn daemon_log_count(profile: &Path) -> usize {
    std::fs::read_dir(profile.join("daemon-logs"))
        .map(|entries| entries.filter_map(Result::ok).count())
        .unwrap_or(0)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_durable_run_acceptance(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line).is_ok_and(|value| {
        value["run_id"].as_str().is_some()
            && value["payload"]["type"] == "run_state"
            && value["payload"]["state"] == "queued"
    })
}

/// The real sibling daemon answers `account.list`; the CLI projection must
/// never widen to descriptor Debug/serde fields when human or JSON evolves.
#[test]
fn account_list_json_uses_daemon_rpc_and_exposes_only_the_safe_projection() {
    let mut command = haider();
    seed_cli_account(&mut command, "probe-json");
    let output = command
        .args(["account", "list", "--json"])
        .output()
        .expect("account list runs");
    assert!(
        output.status.success(),
        "stderr: {}\ndaemon log:\n{}",
        String::from_utf8_lossy(&output.stderr),
        daemon_logs(&command.profile)
    );
    assert!(output.stderr.is_empty());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("list JSON");
    assert_eq!(value["schema"], "haider.accounts.v1");
    let account = value["accounts"][0].as_object().expect("account object");
    assert_eq!(account.len(), 4, "only the four sanctioned fields");
    assert_eq!(account["alias"], "probe-json");
    assert_eq!(account["provider"], "anthropic");
    assert_eq!(account["auth_kind"], "api_key");
    assert!(account["created"].is_null());
    let output = String::from_utf8(output.stdout).expect("UTF-8 output");
    for secret in [
        "SECRET-ENDPOINT",
        "TOKEN-SENTINEL",
        "SECRET-IDENTITY-SENTINEL",
        "SECRET-LABEL-SENTINEL",
        "keychain_missing",
    ] {
        assert!(!output.contains(secret), "list leaked {secret}: {output}");
    }
}

/// MUTATION CHECK: delete/invert the `--confirm` gate. Expected RUNTIME
/// failure: this command succeeds, starts a daemon, or changes accounts.json.
#[test]
fn account_remove_without_confirm_cannot_reach_the_daemon_or_mutate() {
    let mut command = haider();
    let before = seed_cli_account(&mut command, "probe-unconfirmed");
    let output = command
        .args(["account", "remove", "probe-unconfirmed"])
        .output()
        .expect("unconfirmed account remove runs");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 stderr");
    assert!(stderr.contains("would remove account `probe-unconfirmed`"));
    assert!(stderr.contains("--confirm"));
    assert!(
        daemon_pid(&command.profile).is_none(),
        "daemon must not start"
    );
    assert_eq!(
        std::fs::read(command.profile.join("accounts.json")).expect("accounts remain"),
        before
    );
}

#[test]
fn account_remove_confirmed_uses_the_daemon_and_commits_removal() {
    let mut command = haider();
    seed_cli_account(&mut command, "probe-confirmed");
    let output = command
        .args(["account", "remove", "probe-confirmed", "--confirm"])
        .output()
        .expect("confirmed account remove runs");
    assert!(
        output.status.success(),
        "stderr: {}\ndaemon log:\n{}",
        String::from_utf8_lossy(&output.stderr),
        daemon_logs(&command.profile)
    );
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).expect("UTF-8 stdout"),
        "removed account `probe-confirmed`\n"
    );
    let descriptors: Vec<haider_protocol::credential::CredentialDescriptor> =
        serde_json::from_slice(
            &std::fs::read(command.profile.join("accounts.json")).expect("accounts projection"),
        )
        .expect("accounts JSON");
    assert!(descriptors.is_empty(), "confirmed removal must commit");
}

/// MUTATION CHECK: route `codex` to `ClaudeCode`. Expected runtime failure:
/// the parsed source differs from the source the daemon must read.
#[test]
fn import_codex_dispatches_to_codex_source() {
    assert_eq!(
        parse_import_dispatch(&["codex".to_owned()]),
        Ok(ImportDispatch::Source(ImportSource::Codex))
    );
}

/// MUTATION CHECK: reject the `claude-code` match arm. Expected runtime
/// failure: this supported source parses as an error.
#[test]
fn import_claude_code_dispatches_to_claude_source() {
    assert_eq!(
        parse_import_dispatch(&["claude-code".to_owned()]),
        Ok(ImportDispatch::Source(ImportSource::ClaudeCode))
    );
}

/// MUTATION CHECK: make bare import default to Codex. Expected runtime
/// failure: the parser performs an import instead of selecting the safe
/// existence-only listing.
#[test]
fn bare_import_dispatches_to_source_listing() {
    assert_eq!(parse_import_dispatch(&[]), Ok(ImportDispatch::List));
}

/// MUTATION CHECK: accept an arbitrary import source. Expected runtime
/// failure: `other-cli` no longer returns the usage error asserted here.
#[test]
fn unknown_import_source_is_rejected() {
    let error = parse_import_dispatch(&["other-cli".to_owned()]).expect_err("unknown source");
    assert!(error.contains("unknown source `other-cli`"));
}

/// MUTATION CHECK: move the accepted record after the first envelope, omit
/// its cursor, or send it to stderr. Expected runtime failure: the first-line
/// schema/order assertions fail before any model output is inspected.
#[test]
fn run_jsonl_announces_acceptance_before_lf_framed_envelopes() {
    let out = haider()
        .args(["run", "--provider", "fake", "--jsonl", "hello"])
        .output()
        .expect("binary runs");
    assert!(
        out.status.success(),
        "exit {:?}, stderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    assert!(out.stdout.ends_with(b"\n"));
    assert!(!out.stdout.contains(&b'\r'));

    let text = String::from_utf8(out.stdout).expect("utf8");
    let mut lines = text.lines();
    let accepted: serde_json::Value =
        serde_json::from_str(lines.next().expect("accepted line")).expect("accepted JSON");
    assert_eq!(accepted["event"], "accepted");
    assert!(
        accepted["session_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert!(accepted["head_seq"].as_u64().is_some_and(|seq| seq > 0));
    assert_eq!(accepted.as_object().expect("accepted object").len(), 3);
    let envelopes: Vec<RawEnvelope> = lines
        .filter_map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).expect("JSONL line");
            (value["schema"] != "haider.run.v1")
                .then(|| serde_json::from_value(value).expect("RawEnvelope JSONL line"))
        })
        .collect();
    assert!(!envelopes.is_empty());
    assert_eq!(accepted["session_id"], envelopes[0].session_id.as_str());
    assert_eq!(accepted["head_seq"], envelopes[0].seq);
    assert!(
        envelopes
            .windows(2)
            .all(|pair| pair[1].seq == pair[0].seq + 1)
    );
    assert_eq!(
        envelopes.last().map(typed),
        Some(Some(EventPayload::RunState(RunState::Done)))
    );
    let terminals = envelopes
        .iter()
        .filter(|envelope| envelope.payload.get("terminal_kind").is_some())
        .collect::<Vec<_>>();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0].payload["terminal_kind"], "success");
    let response = envelopes
        .iter()
        .find_map(|envelope| match typed(envelope)? {
            EventPayload::Item(ItemEvent::Completed {
                item: TurnItem::AgentMessage { text },
                ..
            }) => Some(text),
            _ => None,
        });
    assert_eq!(
        response.map(|text| text.to_owned_string()).as_deref(),
        Some("fake response: hello")
    );
}

#[test]
fn run_json_is_one_stable_typed_stream_summary() {
    let out = haider_with_boot_retry(&["run", "--provider", "fake", "--json", "-p", "hello"], &[]);
    assert!(
        out.status.success(),
        "exit {:?}, stderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.ends_with(b"\n"));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("run JSON");
    assert_eq!(value["schema"], "haider.run.v1");
    assert_eq!(value["response"], "fake response: hello");
    let events = value["events"].as_array().expect("typed events");
    assert!(events.iter().any(|event| {
        event["payload"]["type"] == "item"
            && event["payload"]["event"] == "completed"
            && event["payload"]["item"]["item"] == "agent_message"
    }));
    assert_eq!(
        events.last().map(|event| &event["payload"]),
        Some(&serde_json::json!({
            "type":"run_state",
            "state":"done",
            "terminal_kind":"success",
            "provider_request": {
                "session_id": value["session_id"],
                "run_id": value["run_id"],
                "turn_ordinal": 1,
                "request_ordinal": 1,
                "request_kind": "primary"
            },
            "provider_finish_reason": "end_turn"
        }))
    );
}

#[test]
fn run_prompt_flag_and_piped_stdin_are_process_parity() {
    let inline = haider_with_boot_retry(&["run", "--provider", "fake", "-p", "hello"], &[]);
    let piped = haider_with_stdin_boot_retry(&["run", "--provider", "fake", "-"], b"hello\r\n");
    assert_eq!(inline.status.code(), Some(0));
    assert_eq!(piped.status.code(), inline.status.code());
    assert_eq!(piped.stdout, inline.stdout);
    for stderr in [&inline.stderr, &piped.stderr] {
        let stderr = String::from_utf8_lossy(stderr);
        assert!(stderr.starts_with("session "), "stderr: {stderr}");
    }
}

enum DetachedLifecycleFailure {
    AlreadyTerminal,
    Other(String),
}

fn detached_run_lifecycle_attempt() -> Result<(), DetachedLifecycleFailure> {
    let mut starter = haider();
    starter
        .args([
            "run",
            "--provider",
            "fake",
            "--start",
            "--json",
            "-p",
            "wait",
        ])
        .env("HAIDER_TEST_FAKE_PROVIDER", r#"[{"step":"hang"}]"#);
    let started = output_with_boot_retry(&mut starter);
    if !started.status.success() {
        return Err(DetachedLifecycleFailure::Other(format!(
            "start stderr: {}",
            String::from_utf8_lossy(&started.stderr)
        )));
    }
    let started: serde_json::Value = serde_json::from_slice(&started.stdout)
        .map_err(|error| DetachedLifecycleFailure::Other(format!("start JSON: {error}")))?;
    if started["outcome"] != "started" {
        return Err(DetachedLifecycleFailure::Other(format!(
            "unexpected start outcome: {}",
            started["outcome"]
        )));
    }
    let run_id = started["run_id"]
        .as_str()
        .ok_or_else(|| DetachedLifecycleFailure::Other("start omitted run id".into()))?
        .to_owned();

    let invoke = |arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_haider"));
        configure_test_home(&mut command, &starter.profile);
        command
            .args(arguments)
            .env("HAIDER_PROFILE_DIR", &starter.profile)
            .env("HAIDER_DISCOVERY_DISABLED", "1")
            .env("HAIDER_TEST_FAKE_PROVIDER", r#"[{"step":"hang"}]"#);
        bounded_output(&mut command, None)
    };
    let status = invoke(&["run", "--status", &run_id, "--json"]);
    if !status.status.success() {
        return Err(DetachedLifecycleFailure::Other(format!(
            "status stderr: {}",
            String::from_utf8_lossy(&status.stderr)
        )));
    }
    let status: serde_json::Value = serde_json::from_slice(&status.stdout)
        .map_err(|error| DetachedLifecycleFailure::Other(format!("status JSON: {error}")))?;
    if status["schema"] != "haider.run.status.v1" || status["result"]["run_id"] != run_id {
        return Err(DetachedLifecycleFailure::Other(format!(
            "unexpected lifecycle status: {status}"
        )));
    }

    let stopped = invoke(&["run", "--stop", &run_id, "--json"]);
    if !stopped.status.success() {
        return Err(DetachedLifecycleFailure::Other(format!(
            "stop stderr: {}",
            String::from_utf8_lossy(&stopped.stderr)
        )));
    }
    let stopped: serde_json::Value = serde_json::from_slice(&stopped.stdout)
        .map_err(|error| DetachedLifecycleFailure::Other(format!("stop JSON: {error}")))?;
    if stopped["schema"] != "haider.run.stop.v1" {
        return Err(DetachedLifecycleFailure::Other(format!(
            "unexpected stop response: {stopped}"
        )));
    }
    match stopped["result"]["status"].as_str() {
        Some("accepted") => Ok(()),
        Some("already_terminal") => Err(DetachedLifecycleFailure::AlreadyTerminal),
        status => Err(DetachedLifecycleFailure::Other(format!(
            "unexpected stop status: {status:?}"
        ))),
    }
}

#[test]
fn detached_run_lifecycle_is_addressable_by_run_id() {
    let result = detached_run_lifecycle_attempt();
    #[cfg(windows)]
    let result = match result {
        // One bounded retry starts a wholly fresh profile, daemon, run, and
        // command identity. AlreadyTerminal never counts as cancellation.
        Err(DetachedLifecycleFailure::AlreadyTerminal) => detached_run_lifecycle_attempt(),
        result => result,
    };
    match result {
        Ok(()) => {}
        Err(DetachedLifecycleFailure::AlreadyTerminal) => {
            panic!("fresh hanging run became terminal before cancellation")
        }
        Err(DetachedLifecycleFailure::Other(message)) => panic!("{message}"),
    }
}

/// A process death after durable provider admission but before the first
/// response is an ambiguous crash window. Restart must park the original run
/// behind the typed recovery door; probing it must not reissue the provider
/// request or consume the next fake-provider segment.
#[cfg(unix)]
#[test]
fn kill9_after_provider_admission_exposes_typed_probe_recovery() {
    let blocked_script = r#"[{"step":"delay","ms":30000},{"step":"emit_text","text":"too late"},{"step":"finish","reason":"end_turn"}]"#;
    let recovered_script = r#"[{"step":"emit_text","text":"fresh-after-probe"},{"step":"finish","reason":"end_turn"}]"#;
    let mut starter = haider();
    starter
        .args([
            "run",
            "--provider",
            "fake",
            "--start",
            "--json",
            "-p",
            "kill9 admission recovery",
        ])
        .env("HAIDER_TEST_FAKE_PROVIDER", blocked_script);
    let started = output_with_boot_retry(&mut starter);
    assert!(
        started.status.success(),
        "start stderr: {}; daemon logs: {}",
        String::from_utf8_lossy(&started.stderr),
        daemon_logs(&starter.profile)
    );
    let started: serde_json::Value = serde_json::from_slice(&started.stdout).expect("start JSON");
    assert_eq!(started["outcome"], "started");
    let session_id = started["session_id"]
        .as_str()
        .expect("start session id")
        .to_owned();
    let run_id = started["run_id"].as_str().expect("start run id").to_owned();

    let invoke = |arguments: &[&str], script: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_haider"));
        configure_test_home(&mut command, &starter.profile);
        command
            .args(arguments)
            .env("HAIDER_PROFILE_DIR", &starter.profile)
            .env("HAIDER_DISCOVERY_DISABLED", "1")
            .env("HAIDER_TEST_FAKE_PROVIDER", script);
        bounded_output(&mut command, None)
    };

    let admission_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = invoke(&["run", "--status", &run_id, "--json"], blocked_script);
        assert!(
            status.status.success(),
            "admission status stderr: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        let status: serde_json::Value =
            serde_json::from_slice(&status.stdout).expect("admission status JSON");
        if status["result"]["state"]["state"] == "streaming" {
            break;
        }
        assert!(
            Instant::now() < admission_deadline,
            "run never reached the post-admission pre-response streaming state: {status}"
        );
        thread::sleep(Duration::from_millis(20));
    }

    let killed_pid = live_daemon_pid(&starter.profile);
    let killed = Command::new("kill")
        .args(["-9", &killed_pid.to_string()])
        .status()
        .expect("invoke real kill -9");
    assert!(killed.success(), "kill -9 failed for daemon {killed_pid}");
    let death_deadline = Instant::now() + Duration::from_secs(5);
    while process_is_alive(killed_pid) {
        assert!(
            Instant::now() < death_deadline,
            "killed daemon {killed_pid} remained alive"
        );
        thread::sleep(Duration::from_millis(10));
    }

    let probe = invoke(
        &["session", &session_id, "recover", "--probe", "--json"],
        recovered_script,
    );
    assert!(
        probe.status.success(),
        "probe stdout: {}; stderr: {}; daemon logs: {}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr),
        daemon_logs(&starter.profile)
    );
    let probe: serde_json::Value =
        serde_json::from_slice(&probe.stdout).expect("recovery probe JSON");
    assert_eq!(probe["schema"], "haider.session_recovery.v1");
    assert_eq!(probe["session_id"], session_id);
    assert_eq!(probe["chosen_option"], "probe");
    assert_eq!(probe["completed"], true);
    assert_eq!(probe["resulting_run_state"], "effect_unknown");
    assert_eq!(probe["resulting_run_id"], run_id);
    let menu_id = probe["menu_id"].as_str().expect("opening recovery menu id");
    let resolution_seq = probe["resolution_seq"]
        .as_u64()
        .expect("durable recovery resolution sequence");
    assert_eq!(
        probe["replacement_menu_id"],
        format!("{menu_id}-probe-{resolution_seq}")
    );

    let fresh = invoke(
        &[
            "run",
            "--provider",
            "fake",
            "--json",
            "-p",
            "fresh request after recovery probe",
        ],
        recovered_script,
    );
    assert!(
        fresh.status.success(),
        "fresh run stdout: {}; stderr: {}; daemon logs: {}",
        String::from_utf8_lossy(&fresh.stdout),
        String::from_utf8_lossy(&fresh.stderr),
        daemon_logs(&starter.profile)
    );
    let fresh: serde_json::Value = serde_json::from_slice(&fresh.stdout).expect("fresh run JSON");
    assert_eq!(fresh["outcome"], "done");
    assert!(
        fresh["response"]
            .as_str()
            .is_some_and(|response| response.contains("fresh-after-probe")),
        "recovery probe consumed the fresh provider segment: {fresh}"
    );
}

#[test]
fn unknown_lifecycle_run_is_a_machine_readable_error() {
    let out = haider_with_boot_retry(&["run", "--status", "missing-run", "--json"], &[]);
    assert!(!out.status.success());
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("status error JSON");
    assert_eq!(value["schema"], "haider.run.status.v1");
    assert!(value["result"].is_null());
    assert_eq!(value["error"]["code"], "not_found");
}

#[test]
fn headless_output_limit_defaults_above_4096_and_honors_override() {
    for (extra, expected) in [
        (Vec::<&str>::new(), 30_000),
        (vec!["--max-output-tokens", "12345"], 12_345),
    ] {
        let mut command = haider();
        command.args(["run", "--provider", "fake", "--json"]);
        command.args(extra);
        command
            .args(["-p", "output limit pin"])
            .env("HAIDER_TEST_FAKE_PROVIDER", DEFAULT_FAKE_SCRIPT)
            .env("HAIDER_RUN_DAEMON_IDLE_TTL_MS", "0");
        let output = output_with_boot_retry(&mut command);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let result: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("headless JSON");
        let configured = result["events"]
            .as_array()
            .expect("events")
            .iter()
            .find(|event| event["payload"]["type"] == "headless_run_configured")
            .expect("headless configuration event");
        assert_eq!(configured["payload"]["max_output_tokens"], expected);
    }
}

#[test]
fn replay_is_a_read_only_exact_durable_projection() {
    let mut source = haider();
    source
        .args([
            "run",
            "--provider",
            "fake",
            "--allow-writes",
            "--seed",
            "0",
            "--json",
            "-p",
            "repeat",
        ])
        .env(
            "HAIDER_TEST_FAKE_PROVIDER",
            r#"[{"step":"emit_text","text":"ORIGINAL"},{"step":"emit_usage","usage":{"input":2,"output":1,"reasoning":0,"cached":0,"source":"locally_exact"}},{"step":"finish","reason":"end_turn"}]"#,
        )
        .env("HAIDER_RUN_DAEMON_IDLE_TTL_MS", "0");
    let original = output_with_boot_retry(&mut source);
    assert!(
        original.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&original.stderr)
    );
    let original: serde_json::Value =
        serde_json::from_slice(&original.stdout).expect("source JSON");
    let run_id = original["run_id"].as_str().expect("source run id");
    let session_id = original["session_id"].as_str().expect("source session id");
    assert!(
        original["events"]
            .as_array()
            .is_some_and(|events| events.iter().any(|event| {
                event["payload"]["type"] == "headless_run_configured"
                    && event["payload"]["permission_overrides"]["allow_writes"] == true
                    && event["payload"]["seed"] == 0
                    && event["payload"]["provider"] == "fake"
                    && event["payload"]["model"] == "fake-model"
                    && event["payload"]["max_output_tokens"]
                        .as_u64()
                        .is_some_and(|tokens| tokens > 0)
                    && event["payload"]["cwd"]
                        .as_str()
                        .is_some_and(|cwd| !cwd.is_empty())
            }))
    );

    let mut replay_command = Command::new(env!("CARGO_BIN_EXE_haider"));
    configure_test_home(&mut replay_command, &source.profile);
    replay_command
        .args(["run", "--replay", run_id])
        .env("HAIDER_PROFILE_DIR", &source.profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1")
        .env(
            "HAIDER_TEST_FAKE_PROVIDER",
            r#"[{"step":"emit_text","text":"REEXECUTED"},{"step":"emit_usage","usage":{"input":7,"output":3,"reasoning":0,"cached":0,"source":"estimated"}},{"step":"finish","reason":"end_turn"}]"#,
        )
        .env("HAIDER_RUN_DAEMON_IDLE_TTL_MS", "0");
    let replay = output_with_boot_retry(&mut replay_command);
    assert!(
        replay.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&replay.stderr)
    );
    let replay_bytes = replay.stdout.clone();
    let replay: serde_json::Value = serde_json::from_slice(&replay.stdout).expect("replay JSON");
    assert_eq!(replay["schema"], "haider.run.replay.v1");
    assert_eq!(replay["mode"], "durable_journal");
    assert_eq!(replay["source_run_id"], run_id);
    assert_eq!(replay["session_id"], session_id);
    assert_eq!(replay["provider_requests"], 0);
    assert_eq!(replay["response"], "ORIGINAL");
    assert_eq!(replay["events"], original["events"]);
    assert_eq!(replay["integrity"]["sequences_strictly_increasing"], true);
    assert_eq!(replay["integrity"]["run_id_stable"], true);
    assert_eq!(replay["integrity"]["exactly_one_typed_terminal"], true);
    assert_eq!(replay["integrity"]["terminal_seq_matches_status"], true);
    assert_eq!(
        replay["equivalence"]["definition"],
        "durable_run_projection_v1"
    );
    assert_eq!(replay["equivalence"]["final_text_matches"], true);
    assert_eq!(replay["equivalence"]["tool_trace_matches"], true);
    assert_eq!(replay["equivalence"]["usage_matches"], true);
    assert_eq!(replay["equivalence"]["terminal_matches"], true);
    assert_eq!(replay["equivalence"]["equivalent"], true);

    // The daemon above exits after every command. A second replay therefore
    // observes a different live daemon/worker generation, but the immutable
    // source-run projection must remain byte-for-byte identical.
    let mut repeated_replay = Command::new(env!("CARGO_BIN_EXE_haider"));
    configure_test_home(&mut repeated_replay, &source.profile);
    repeated_replay
        .args(["run", "--replay", run_id])
        .env("HAIDER_PROFILE_DIR", &source.profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1")
        .env_remove("HAIDER_TEST_FAKE_PROVIDER")
        .env("HAIDER_RUN_DAEMON_IDLE_TTL_MS", "0");
    let repeated_replay = output_with_boot_retry(&mut repeated_replay);
    assert!(
        repeated_replay.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&repeated_replay.stderr)
    );
    assert_eq!(repeated_replay.stdout, replay_bytes);

    // A re-execution would consume the poison script above and append a
    // second session. The read-only command leaves the durable cardinality at
    // exactly the source session and succeeds without credentials/provider IO.
    let mut status_command = Command::new(env!("CARGO_BIN_EXE_haider"));
    configure_test_home(&mut status_command, &source.profile);
    status_command
        .args(["status", "--json"])
        .env("HAIDER_PROFILE_DIR", &source.profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1")
        .env_remove("HAIDER_TEST_FAKE_PROVIDER");
    let status = output_with_boot_retry(&mut status_command);
    assert!(
        status.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status JSON");
    assert_eq!(status["session_count"], 1);
}

fn jsonl_raw_run_envelope_lines(output: &[u8], run_id: &RunId) -> Vec<Vec<u8>> {
    output
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .skip(1)
        .filter(|line| {
            if serde_json::from_slice::<serde_json::Value>(line).expect("JSONL line")["schema"]
                == "haider.run.v1"
            {
                return false;
            }
            serde_json::from_slice::<RawEnvelope>(line)
                .expect("live RawEnvelope line")
                .run_id
                .as_ref()
                == Some(run_id)
        })
        // Selection parses only the run id. Comparison retains the original
        // bytes and never serializes the envelope again.
        .map(<[u8]>::to_vec)
        .collect()
}

/// Extracts the literal object slices from the replay document's `events`
/// array. Parsing and reserializing here would hide ordering/encoding drift,
/// which is exactly what this byte-parity pin is intended to catch.
fn replay_raw_event_elements(output: &[u8]) -> Vec<Vec<u8>> {
    let marker = b"\"events\":[";
    let marker_offset = output
        .windows(marker.len())
        .position(|window| window == marker)
        .expect("replay document events array");
    let mut cursor = marker_offset + marker.len();
    let mut events = Vec::new();
    while output.get(cursor) != Some(&b']') {
        let start = cursor;
        let mut depth = 0_usize;
        let mut in_string = false;
        let mut escaped = false;
        loop {
            let byte = *output.get(cursor).expect("complete replay event object");
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
            } else {
                match byte {
                    b'"' => in_string = true,
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth = depth.checked_sub(1).expect("balanced replay JSON");
                        if depth == 0 {
                            cursor += 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            cursor += 1;
        }
        events.push(output[start..cursor].to_vec());
        match output.get(cursor) {
            Some(b',') => cursor += 1,
            Some(b']') => {}
            other => panic!("unexpected replay array delimiter: {other:?}"),
        }
    }
    events
}

fn assert_jsonl_replay_raw_parity(source: &HaiderCommand, live: &std::process::Output) {
    let live_events = parse_jsonl(&live.stdout);
    let run_id = live_events
        .iter()
        .find_map(|envelope| envelope.run_id.as_ref())
        .expect("live run id");
    let mut replay = Command::new(env!("CARGO_BIN_EXE_haider"));
    configure_test_home(&mut replay, &source.profile);
    replay
        .args(["run", "--replay", run_id.as_str()])
        .env("HAIDER_PROFILE_DIR", &source.profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1")
        // A replay must not touch this deliberately unusable provider script.
        .env(
            "HAIDER_TEST_FAKE_PROVIDER",
            r#"[{"step":"malformed_frame"}]"#,
        )
        .env("HAIDER_RUN_DAEMON_IDLE_TTL_MS", "0");
    let replay = output_with_boot_retry(&mut replay);
    assert!(
        replay.status.success(),
        "replay stderr: {}",
        String::from_utf8_lossy(&replay.stderr)
    );
    let replay_document: serde_json::Value =
        serde_json::from_slice(&replay.stdout).expect("replay document");
    assert_eq!(replay_document["provider_requests"], 0);

    // The run contract declares no non-durable fields inside RawEnvelope, so
    // this comparison intentionally performs zero normalization: ids, cursor,
    // timestamps, render flags, payload fields, key order, and encoding all
    // remain byte-for-byte identical for the same retained journal rows.
    assert_eq!(
        replay_raw_event_elements(&replay.stdout),
        jsonl_raw_run_envelope_lines(&live.stdout, run_id)
    );
}

/// Pins literal live/replay parity for every durable run-correlated row in
/// both ordinary text and tool turns, plus errored/cancelled variants.
#[test]
fn live_jsonl_and_durable_replay_are_byte_identical_for_text_tool_error_and_cancel() {
    let cases = [
        (
            "text",
            r#"[{"step":"emit_text","text":"byte exact"},{"step":"finish","reason":"end_turn"}]"#,
            0,
            "done",
            "success",
            None,
        ),
        (
            "tool",
            r#"[
                {"step":"emit_tool_call","call_id":"read-1","name":"fs_read","args":{"path":"missing.txt"}},
                {"step":"finish","reason":"tool_use"},
                {"step":"expect_tool_result","call_id":"read-1"},
                {"step":"emit_text","text":"tool completed"},
                {"step":"finish","reason":"end_turn"}
            ]"#,
            0,
            "done",
            "success",
            None,
        ),
        (
            "error",
            r#"[{"step":"malformed_frame"}]"#,
            i32::from(EX_PROVIDER),
            "errored",
            "provider_error",
            Some("provider_error"),
        ),
        (
            "cancel",
            r#"[{"step":"finish","reason":"cancelled"}]"#,
            i32::from(EX_CANCELLED),
            "cancelled",
            "cancellation",
            None,
        ),
    ];

    for (label, script, expected_exit, state, terminal_kind, error_code) in cases {
        let mut source = haider();
        source
            .args(["run", "--provider", "fake", "--jsonl", label])
            .env("HAIDER_TEST_FAKE_PROVIDER", script)
            .env("HAIDER_RUN_DAEMON_IDLE_TTL_MS", "0");
        let live = output_with_boot_retry(&mut source);
        assert_eq!(
            live.status.code(),
            Some(expected_exit),
            "{label} stderr: {}; stdout: {}",
            String::from_utf8_lossy(&live.stderr),
            String::from_utf8_lossy(&live.stdout)
        );
        let envelopes = parse_jsonl(&live.stdout);
        let terminal = envelopes.last().expect("live terminal envelope");
        assert_eq!(terminal.payload["state"], state, "case {label}");
        assert_eq!(
            terminal.payload["terminal_kind"], terminal_kind,
            "case {label}"
        );
        assert_eq!(
            terminal
                .payload
                .get("error_code")
                .and_then(|value| value.as_str()),
            error_code,
            "case {label}"
        );
        assert_jsonl_replay_raw_parity(&source, &live);
    }
}

#[test]
fn malformed_attempt_stays_failed_after_successful_repair_in_jsonl_and_replay() {
    let script = serde_json::json!([
        {"step":"emit_tool_call_start", "call_id":"bad-1", "name":"fs_read"},
        {"step":"emit_tool_args_delta", "call_id":"bad-1", "fragment":"{broken"},
        {"step":"emit_tool_call_end", "call_id":"bad-1"},
        {"step":"finish", "reason":"tool_use"},
        {"step":"expect_tool_result", "call_id":"bad-1"},
        {"step":"emit_tool_call", "call_id":"good-2", "name":"fs_read", "args":{"path":"input.txt"}},
        {"step":"finish", "reason":"tool_use"},
        {"step":"expect_tool_result", "call_id":"good-2"},
        {"step":"emit_text", "text":"repair complete"},
        {"step":"finish", "reason":"end_turn"}
    ]);
    let mut source = haider();
    std::fs::write(
        source
            .profile
            .parent()
            .expect("profile parent")
            .join("workspace/input.txt"),
        "repair input",
    )
    .expect("repair input file");
    source
        .args(["run", "--provider", "fake", "--jsonl", "repair the read"])
        .env("HAIDER_TEST_FAKE_PROVIDER", script.to_string())
        .env("HAIDER_RUN_DAEMON_IDLE_TTL_MS", "0");
    let live = output_with_boot_retry(&mut source);
    assert!(
        live.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&live.stderr)
    );
    let events = parse_jsonl(&live.stdout);
    let completions = events
        .iter()
        .filter(|event| {
            event.payload["event"] == "completed" && event.payload["item"]["item"] == "tool_call"
        })
        .collect::<Vec<_>>();
    assert_eq!(completions.len(), 2, "one completion per distinct attempt");
    assert_eq!(completions[0].payload["item"]["call_id"], "bad-1");
    assert_eq!(completions[0].payload["item"]["status"], "failed");
    assert_eq!(completions[0].payload["failed"], true);
    assert_eq!(completions[0].payload["reason"], "malformed_tool_call");
    assert_eq!(completions[0].payload["repaired"], true);
    assert_eq!(completions[1].payload["item"]["call_id"], "good-2");
    assert_eq!(completions[1].payload["item"]["status"], "completed");
    assert!(completions[0].seq < completions[1].seq);
    assert!(
        !events
            .iter()
            .any(|event| event.payload["type"] == "run_failed")
    );
    assert_eq!(events.last().expect("terminal").payload["state"], "done");
    assert_jsonl_replay_raw_parity(&source, &live);
}

#[test]
fn replay_is_sealed_at_terminal_before_late_same_run_task_facts() {
    let script = serde_json::json!([
        {
            "step": "emit_tool_call",
            "call_id": "background-replay-1",
            "name": "exec",
            "args": {
                "command": replay_background_command(),
                "background": true,
                "name": "replay-late-task"
            }
        },
        {"step": "finish", "reason": "tool_use"},
        {"step": "expect_tool_result", "call_id": "background-replay-1"},
        {"step": "emit_text", "text": "sealed before task completion"},
        {"step": "finish", "reason": "end_turn"}
    ])
    .to_string();
    let mut source = haider();
    source
        .args([
            "run",
            "--provider",
            "fake",
            "--allow-exec",
            "--json",
            "-p",
            "start a background task",
        ])
        .env("HAIDER_TEST_FAKE_PROVIDER", script);
    let source_output = output_with_boot_retry(&mut source);
    assert!(
        source_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&source_output.stderr)
    );
    let source_json: serde_json::Value =
        serde_json::from_slice(&source_output.stdout).expect("source JSON");
    let run_id = source_json["run_id"].as_str().expect("source run id");
    let session_id = source_json["session_id"]
        .as_str()
        .expect("source session id");
    assert_eq!(
        source_json["background_tasks_running"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );

    let replay = |profile: &Path| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_haider"));
        configure_test_home(&mut command, profile);
        command
            .args(["run", "--replay", run_id])
            .env("HAIDER_PROFILE_DIR", profile)
            .env("HAIDER_DISCOVERY_DISABLED", "1")
            .env_remove("HAIDER_TEST_FAKE_PROVIDER");
        command.output().expect("replay executes")
    };
    let before_completion = replay(&source.profile);
    assert!(
        before_completion.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&before_completion.stderr)
    );

    let workspace = source
        .profile
        .parent()
        .expect("profile parent")
        .join("workspace");
    std::fs::write(workspace.join("replay-release"), b"release").expect("release background task");
    let before_json: serde_json::Value =
        serde_json::from_slice(&before_completion.stdout).expect("initial replay JSON");
    let terminal_seq = before_json["terminal_seq"]
        .as_u64()
        .expect("run terminal sequence");
    let task_id = source_json["background_tasks_running"][0]["task_id"]
        .as_str()
        .expect("background task id");
    await_replay_task_completion(&source.profile, session_id, run_id, task_id, terminal_seq);

    let after_completion = replay(&source.profile);
    assert!(
        after_completion.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&after_completion.stderr)
    );
    assert_eq!(after_completion.stdout, before_completion.stdout);
    let replay_json: serde_json::Value =
        serde_json::from_slice(&after_completion.stdout).expect("replay JSON");
    assert_eq!(
        replay_json["events"]
            .as_array()
            .and_then(|events| events.last())
            .map(|event| &event["payload"]),
        Some(&serde_json::json!({
            "type": "run_state",
            "state": "done",
            "terminal_kind": "success",
            "provider_request": {
                "session_id": session_id,
                "run_id": run_id,
                "turn_ordinal": 1,
                "request_ordinal": 2,
                "request_kind": "primary"
            },
            "provider_finish_reason": "end_turn"
        }))
    );
}

#[test]
fn session_readiness_and_resume_are_finite_event_driven_json_barriers() {
    let mut source = haider();
    source
        .args(["run", "--provider", "fake", "--json", "-p", "ready"])
        .env("HAIDER_RUN_DAEMON_IDLE_TTL_MS", "0");
    let source_output = output_with_boot_retry(&mut source);
    assert!(
        source_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&source_output.stderr)
    );
    let source_json: serde_json::Value =
        serde_json::from_slice(&source_output.stdout).expect("source JSON");
    let session_id = source_json["session_id"]
        .as_str()
        .expect("source session id");

    let mut ready = Command::new(env!("CARGO_BIN_EXE_haider"));
    configure_test_home(&mut ready, &source.profile);
    ready
        .args([
            "sessions",
            "wait-ready",
            "--count",
            "1",
            "--session",
            session_id,
            "--timeout",
            "2s",
            "--json",
        ])
        .env("HAIDER_PROFILE_DIR", &source.profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1");
    let ready = output_with_boot_retry(&mut ready);
    assert!(
        ready.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ready.stderr)
    );
    let ready: serde_json::Value = serde_json::from_slice(&ready.stdout).expect("readiness JSON");
    assert_eq!(ready["schema"], "haider.sessions.ready.v1");
    assert_eq!(ready["ready"], true);
    assert_eq!(ready["daemon_ready"], true);
    assert_eq!(ready["expected_count"], 1);
    assert_eq!(ready["ready_count"], 1);
    assert_eq!(ready["ready_session_ids"], serde_json::json!([session_id]));
    assert_eq!(ready["state_counts"]["idle"], 1);

    let mut resume = Command::new(env!("CARGO_BIN_EXE_haider"));
    configure_test_home(&mut resume, &source.profile);
    resume
        .args(["resume", session_id, "--json", "--timeout", "2s"])
        .env("HAIDER_PROFILE_DIR", &source.profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1");
    let resume = output_with_boot_retry(&mut resume);
    assert!(
        resume.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&resume.stderr)
    );
    let resume: serde_json::Value = serde_json::from_slice(&resume.stdout).expect("resume JSON");
    assert_eq!(resume["schema"], "haider.session.resume.v1");
    assert_eq!(resume["session_id"], session_id);
    assert_eq!(resume["completed"], true);
    assert_eq!(resume["outcome"], "idle");
    assert_eq!(resume["run_state"], "idle");

    let mut unmet = Command::new(env!("CARGO_BIN_EXE_haider"));
    configure_test_home(&mut unmet, &source.profile);
    unmet
        .args([
            "sessions",
            "wait-ready",
            "--count",
            "2",
            "--timeout",
            // Registry #94: this is the same finite 2s barrier used by the
            // adjacent ready/resume probes. A 50ms total budget also wrapped
            // the watch handshake, so a loaded Windows runner could expire
            // before learning the already-running daemon's generation.
            "2s",
            "--json",
        ])
        .env("HAIDER_PROFILE_DIR", &source.profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1");
    let unmet = unmet.output().expect("unmet readiness command runs");
    assert_eq!(unmet.status.code(), Some(i32::from(EX_TIMEOUT)));
    let unmet: serde_json::Value = serde_json::from_slice(&unmet.stdout).expect("unmet JSON");
    assert_eq!(unmet["daemon_ready"], true, "readiness snapshot: {unmet}");
    assert!(
        unmet["daemon_generation"]
            .as_u64()
            .is_some_and(|value| value > 0)
    );
    assert_eq!(unmet["expected_count"], 2);
    assert_eq!(unmet["ready_count"], 1);
    assert_eq!(unmet["total_session_count"], 1);
    assert_eq!(unmet["sessions"].as_array().map(Vec::len), Some(1));
    assert_eq!(unmet["error"]["code"], "timeout");

    let mut timeout = Command::new(env!("CARGO_BIN_EXE_haider"));
    configure_test_home(&mut timeout, &source.profile);
    timeout
        .args([
            "sessions",
            "wait-ready",
            "--count",
            "1",
            "--session",
            "session-does-not-exist",
            "--timeout",
            "10ms",
            "--json",
        ])
        .env("HAIDER_PROFILE_DIR", &source.profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1");
    let timeout = timeout.output().expect("readiness timeout command runs");
    assert_eq!(timeout.status.code(), Some(i32::from(EX_TIMEOUT)));
    let timeout: serde_json::Value = serde_json::from_slice(&timeout.stdout).expect("timeout JSON");
    assert_eq!(timeout["ready"], false);
    assert_eq!(timeout["timed_out"], true);
    assert_eq!(timeout["error"]["code"], "timeout");

    let mut hanging = haider();
    hanging
        .args([
            "run",
            "--provider",
            "fake",
            "--start",
            "--json",
            "-p",
            "stay running",
        ])
        .env("HAIDER_TEST_FAKE_PROVIDER", r#"[{"step":"hang"}]"#);
    let hanging_started = output_with_boot_retry(&mut hanging);
    assert!(
        hanging_started.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&hanging_started.stderr)
    );
    let hanging_started: serde_json::Value =
        serde_json::from_slice(&hanging_started.stdout).expect("hanging start JSON");
    let hanging_session = hanging_started["session_id"]
        .as_str()
        .expect("hanging session id");
    let hanging_run = hanging_started["run_id"].as_str().expect("hanging run id");
    thread::sleep(Duration::from_millis(100));

    let mut running_resume = Command::new(env!("CARGO_BIN_EXE_haider"));
    configure_test_home(&mut running_resume, &hanging.profile);
    running_resume
        .args(["resume", hanging_session, "--json", "--timeout", "2s"])
        .env("HAIDER_PROFILE_DIR", &hanging.profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1");
    let running_resume = running_resume.output().expect("running resume executes");
    assert_eq!(running_resume.status.code(), Some(i32::from(EX_TIMEOUT)));
    let running_resume: serde_json::Value =
        serde_json::from_slice(&running_resume.stdout).expect("running resume JSON");
    assert_eq!(running_resume["daemon_ready"], true);
    assert_eq!(running_resume["session_id"], hanging_session);
    assert_eq!(running_resume["run_id"], hanging_run);
    assert_eq!(running_resume["run_state"], "running");
    assert_eq!(running_resume["outcome"], "timeout");
    assert_eq!(running_resume["error"]["code"], "timeout");

    let mut stop = Command::new(env!("CARGO_BIN_EXE_haider"));
    configure_test_home(&mut stop, &hanging.profile);
    stop.args(["run", "--stop", hanging_run, "--json"])
        .env("HAIDER_PROFILE_DIR", &hanging.profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1");
    let stopped = bounded_output(&mut stop, None);
    assert!(
        stopped.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&stopped.stderr)
    );
}

/// MUTATION CHECK: remove the raw JSONL pre-scan, restrict the typed emitter
/// to single JSON, or omit the final post-acceptance write. Expected runtime
/// failure: one case has empty/non-JSON stdout or does not end in `error`.
#[test]
fn run_jsonl_bootstrap_failures_always_end_in_a_typed_error_record() {
    let malformed = haider()
        .args(["run", "--bogus", "--output", "jsonl"])
        .output()
        .expect("malformed run executes");
    let values = assert_terminal_jsonl_error(&malformed);
    assert_eq!(
        values.last().expect("error")["error"]["code"],
        "invalid_argument"
    );

    let mut invalid_profile = haider();
    std::fs::create_dir_all(&invalid_profile.profile).expect("profile directory");
    std::fs::write(invalid_profile.profile.join("config.json"), b"{")
        .expect("malformed profile config");
    let invalid_profile = invalid_profile
        .args(["run", "--jsonl", "hello"])
        .output()
        .expect("invalid profile run executes");
    let values = assert_terminal_jsonl_error(&invalid_profile);
    assert_eq!(
        values.last().expect("error")["error"]["code"],
        "protocol_mismatch"
    );

    let missing_attachment = haider()
        .args([
            "run",
            "--provider",
            "fake",
            "--jsonl",
            "--attach",
            "missing-fixture.txt",
            "hello",
        ])
        .output()
        .expect("missing attachment run executes");
    let values = assert_terminal_jsonl_error(&missing_attachment);
    assert_eq!(
        values.last().expect("error")["error"]["code"],
        "attachment_io"
    );

    let mut no_account_command = haider();
    let no_account = no_account_command
        .args(["run", "--jsonl", "hello"])
        .output()
        .expect("no-account run executes");
    let no_account_logs = daemon_logs(&no_account_command.profile);
    if no_account.status.code() == Some(69)
        && no_account_logs.contains("bind Unix socket")
        && no_account_logs.contains("Operation not permitted")
    {
        eprintln!("local IPC is sandbox-denied; daemon JSONL cases skipped");
        return;
    }
    let values = assert_terminal_jsonl_error(&no_account);
    assert_eq!(
        values.last().expect("error")["error"]["code"],
        haider_client::ERROR_CODE_NO_ACTIVE_ACCOUNT
    );

    let create_refusal = haider()
        .args([
            "run",
            "--provider",
            "unknown",
            "--model",
            "fixture-model",
            "--jsonl",
            "hello",
        ])
        .output()
        .expect("create-refusal run executes");
    let values = assert_terminal_jsonl_error(&create_refusal);
    assert_eq!(
        values.last().expect("error")["error"]["code"],
        "invalid_argument"
    );

    let atomic_create_refusal = haider()
        .args([
            "run",
            "--provider",
            "fake",
            "--model",
            "fake-model",
            "--effort",
            "definitely-unsupported",
            "--jsonl",
            "hello",
        ])
        .output()
        .expect("atomic create refusal executes");
    let values = assert_terminal_jsonl_error(&atomic_create_refusal);
    assert_eq!(values[0]["event"], "error");
    assert_eq!(
        values.last().expect("error")["error"]["code"],
        "effort_unsupported"
    );
}

/// MUTATION CHECK: change the one-shot lifetime back to Persistent or drop
/// the authenticated ownership token. Expected runtime failure: either PID
/// remains live, the socket/owner file survives, or the profile lock stays
/// held after the command exits.
#[cfg(unix)]
#[test]
fn one_shot_reaps_only_the_daemon_it_spawned_on_success_and_bootstrap_failure() {
    let fake_script = concat!(
        r#"[{"step":"emit_text","text":"done"},{"step":"finish","reason":"end_turn"},"#,
        r#"{"step":"emit_text","text":"done"},{"step":"finish","reason":"end_turn"}]"#,
    );
    let mut success = haider();
    let success_endpoint = configure_isolated_runtime(&mut success);
    let success_traces = success._profile_root.path().join("exit-traces");
    std::fs::create_dir(&success_traces).expect("successful one-shot exit trace directory");
    success
        .env("HAIDER_PHASE_TRACE_DIR", &success_traces)
        .env("HAIDER_TEST_FAKE_PROVIDER", fake_script)
        .env("HAIDER_RUN_DAEMON_IDLE_TTL_MS", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args(["run", "--provider", "fake", "--jsonl", "hello"]);
    let success_child = success.spawn().expect("spawn successful one-shot");
    let success_output = success_child
        .wait_with_output()
        .expect("successful one-shot exits");
    let success_logs = daemon_logs(&success.profile);
    if !success_output.status.success()
        && success_logs.contains("bind Unix socket")
        && success_logs.contains("Operation not permitted")
    {
        eprintln!("local IPC is sandbox-denied; owned-daemon host pin skipped");
        return;
    }
    assert!(
        success_output.status.success(),
        "stdout: {}; stderr: {}; daemon logs: {}",
        String::from_utf8_lossy(&success_output.stdout),
        String::from_utf8_lossy(&success_output.stderr),
        success_logs
    );
    // Checked one-shot shutdown must have finished before CLI return. Do not
    // wait for trace publication here: a missing receipt is itself a failure.
    let success_pid = daemon_identity::published_exit_pid(&success_traces)
        .expect("owned daemon exit trace must be published before CLI return");
    assert!(
        !process_is_alive(success_pid),
        "owned daemon must be reaped"
    );
    assert!(!success_endpoint.exists(), "owned socket must be removed");
    assert!(!success.profile.join("lock.owner").exists());
    wait_for_profile_lock(&success.profile, true);

    let mut bootstrap_failure = haider();
    let failure_endpoint = configure_isolated_runtime(&mut bootstrap_failure);
    let failure_traces = bootstrap_failure._profile_root.path().join("exit-traces");
    std::fs::create_dir(&failure_traces).expect("bootstrap-failing one-shot exit trace directory");
    bootstrap_failure
        .env("HAIDER_PHASE_TRACE_DIR", &failure_traces)
        .env("HAIDER_RUN_DAEMON_IDLE_TTL_MS", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args(["run", "--jsonl", "hello"]);
    let failure_child = bootstrap_failure
        .spawn()
        .expect("spawn bootstrap-failing one-shot");
    let failure_output = failure_child
        .wait_with_output()
        .expect("bootstrap-failing one-shot exits");
    assert_eq!(failure_output.status.code(), Some(65));
    assert_terminal_jsonl_error(&failure_output);
    let failure_pid = daemon_identity::published_exit_pid(&failure_traces)
        .expect("failed owned daemon exit trace must be published before CLI return");
    assert!(
        !process_is_alive(failure_pid),
        "owned daemon must be reaped"
    );
    assert!(!failure_endpoint.exists(), "owned socket must be removed");
    assert!(!bootstrap_failure.profile.join("lock.owner").exists());
    wait_for_profile_lock(&bootstrap_failure.profile, true);
}

/// Regression guard for the measured +1.04 ms cost of accidentally restoring
/// a multi-threaded Tokio runtime to `haider run`. The daemon is already
/// resident, so this observes only the staged CLI: main + its blocking JSONL
/// adapter worker. The durable queued-run envelope fences `turn.submit`, not
/// merely the earlier session-resolution announcement, from the steady-state
/// window; a cold owned-child waiter must never enter this path.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn staged_run_with_resident_daemon_has_two_steady_state_threads() {
    let haider_binary = PathBuf::from(env!("CARGO_BIN_EXE_haider"));
    let warmed = Command::new(&haider_binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("warm staged CLI binary");
    assert!(warmed.success(), "staged CLI warm-up failed: {warmed}");

    let delayed_fake = concat!(
        r#"[{"step":"delay","ms":750},{"step":"emit_text","text":"done"},"#,
        r#"{"step":"finish","reason":"end_turn"}]"#,
    );
    let mut resident = haider();
    let deep_home = resident
        ._profile_root
        .path()
        .join("integration-style-home")
        .join("h".repeat(100));
    std::fs::create_dir_all(&deep_home).expect("create deep machine-user home");
    let mut profile_env = haider_client::ProfileEnv::capture();
    profile_env.profile_dir = Some(resident.profile.clone());
    profile_env.home = Some(deep_home.clone());
    profile_env.user_profile = Some(deep_home.clone());
    profile_env.runtime_dir = None;
    profile_env.xdg_runtime_dir = None;
    let staged_profile = haider_client::resolve_profile(&profile_env)
        .expect("resolve staged deep-HOME profile coordinate");
    assert!(
        !staged_profile.endpoint_path.starts_with(&deep_home),
        "deep HOME must exercise the short endpoint fallback"
    );
    resident
        .env("HOME", &deep_home)
        .env("USERPROFILE", &deep_home)
        .env("HAIDER_TEST_FAKE_PROVIDER", delayed_fake)
        .args(["status", "--json"]);
    let status = resident.output().expect("start resident daemon");
    assert!(
        status.status.success(),
        "resident status failed: {}; daemon logs: {}",
        String::from_utf8_lossy(&status.stderr),
        daemon_logs(&resident.profile)
    );
    let status_document: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("resident status JSON");
    let resident_pid = status_document["daemon"]["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .expect("resident daemon PID");
    assert_eq!(
        status_document["daemon"]["socket_path"].as_str(),
        Some(staged_profile.endpoint_path.to_string_lossy().as_ref()),
        "resident daemon and staged client must share one endpoint"
    );
    let resident_daemon_logs = daemon_log_count(&resident.profile);
    assert_eq!(resident_daemon_logs, 1, "one resident daemon candidate");

    let workspace = resident._profile_root.path().join("workspace");
    let mut command = Command::new(&haider_binary);
    configure_test_home(&mut command, &resident.profile);
    command
        .current_dir(workspace)
        .env("HAIDER_PROFILE_DIR", &resident.profile)
        .env("HOME", &deep_home)
        .env("USERPROFILE", &deep_home)
        .env("HAIDER_DISCOVERY_DISABLED", "1")
        .env("HAIDER_TEST_FAKE_PROVIDER", delayed_fake)
        .args(["run", "--provider", "fake", "--jsonl", "thread guard"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("start staged run thread probe");
    let pid = child.id();
    let staged_stdout = child.stdout.take().expect("capture staged run stdout");
    let (fence_tx, fence_rx) = std::sync::mpsc::sync_channel(1);
    let fence_reader = thread::Builder::new()
        .name("staged-stdout-read".to_owned())
        .spawn(move || {
            let mut stdout = BufReader::new(staged_stdout);
            let mut accepted_line = String::new();
            let fence = (|| {
                match stdout.read_line(&mut accepted_line) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "staged run closed stdout before its session announcement",
                        ));
                    }
                    Ok(_) => {}
                    Err(error) => return Err(error),
                }
                loop {
                    let mut line = String::new();
                    match stdout.read_line(&mut line) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "staged run closed stdout before durable run acceptance",
                            ));
                        }
                        Ok(_) if is_durable_run_acceptance(&line) => {
                            return Ok((accepted_line, line, stdout));
                        }
                        Ok(_) => {}
                        Err(error) => return Err(error),
                    }
                }
            })();
            let _ = fence_tx.send(fence);
        })
        .expect("start bounded acceptance reader");
    let (accepted_line, queued_line, mut stdout) =
        match fence_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(fence)) => fence,
            Ok(Err(error)) => {
                let _ = child.kill();
                let _ = child.wait();
                fence_reader
                    .join()
                    .expect("join failed staged acceptance reader");
                panic!("staged run did not cross its durable acceptance fence: {error}");
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                fence_reader
                    .join()
                    .expect("join timed-out staged acceptance reader");
                panic!("staged run durable acceptance deadline elapsed: {error}");
            }
        };
    fence_reader.join().expect("join staged acceptance reader");
    let accepted: serde_json::Value =
        serde_json::from_str(&accepted_line).expect("staged run acceptance JSON");
    assert_eq!(accepted["event"], "accepted");
    assert!(
        is_durable_run_acceptance(&queued_line),
        "steady-state fence must be the durable queued-run envelope"
    );
    assert_eq!(
        status_daemon_pid(
            &resident
                .arg("--no-spawn")
                .output()
                .expect("resident status")
        ),
        resident_pid,
        "staged run must retain the exact resident daemon generation"
    );
    assert_eq!(
        daemon_log_count(&resident.profile),
        resident_daemon_logs,
        "staged run must not launch a second daemon candidate"
    );
    assert!(
        child
            .try_wait()
            .expect("poll accepted staged run")
            .is_none(),
        "staged run exited before its steady-state thread sample"
    );

    // A multi-threaded runtime keeps the count elevated, while a short-lived
    // reaper or adapter helper can make one instantaneous sample read high.
    // Define steady state as ten consecutive exact-two samples so transients
    // before settling do not weaken the runtime-shape regression guard. On a
    // slow macOS runner each sample forks `ps`; if the deadline expires before
    // ten samples, a nonempty sequence containing only exact-two observations
    // still disproves a persistently elevated multi-threaded runtime.
    const SETTLED_SAMPLE_COUNT: usize = 10;
    let settling_deadline = Instant::now() + Duration::from_millis(500);
    let mut consecutive_exact_two = 0_usize;
    let mut observed_thread_counts = Vec::new();
    loop {
        match staged_process_thread_count(pid).expect("sample staged run steady-state threads") {
            Some(count) => {
                observed_thread_counts.push(count);
                if count == 2 {
                    consecutive_exact_two = consecutive_exact_two.saturating_add(1);
                } else {
                    consecutive_exact_two = 0;
                }
                if consecutive_exact_two == SETTLED_SAMPLE_COUNT {
                    break;
                }
            }
            None if observed_thread_counts.is_empty() => {
                eprintln!(
                    "macOS sandbox denied ps thread inspection; staged thread guard skipped locally"
                );
                break;
            }
            None => panic!(
                "staged run thread inspection became unavailable after observations: \
                 {observed_thread_counts:?}"
            ),
        }
        if Instant::now() >= settling_deadline {
            assert!(
                !observed_thread_counts.is_empty()
                    && observed_thread_counts.iter().all(|count| *count == 2),
                "staged run never settled at exactly two threads for \
                 {SETTLED_SAMPLE_COUNT} consecutive samples, and the bounded sample contained \
                 an excursion; observed {observed_thread_counts:?}"
            );
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let mut remaining_stdout = Vec::new();
    stdout
        .read_to_end(&mut remaining_stdout)
        .expect("drain staged run stdout");
    let output = child.wait_with_output().expect("staged run exits");
    assert!(
        output.status.success(),
        "staged run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// An attached one-shot has no ownership token and must leave the exact
/// incumbent generation serving after completion.
#[cfg(unix)]
#[test]
fn one_shot_never_shuts_down_a_prestarted_incumbent() {
    let mut incumbent = haider();
    let endpoint = configure_isolated_runtime(&mut incumbent);
    let ready = incumbent.output().expect("prestart incumbent");
    let incumbent_logs = daemon_logs(&incumbent.profile);
    if !ready.status.success()
        && incumbent_logs.contains("bind Unix socket")
        && incumbent_logs.contains("Operation not permitted")
    {
        eprintln!("local IPC is sandbox-denied; incumbent host pin skipped");
        return;
    }
    assert!(
        ready.status.success(),
        "stderr: {}; daemon logs: {}",
        String::from_utf8_lossy(&ready.stderr),
        incumbent_logs
    );
    let pid = live_daemon_pid(&incumbent.profile);

    let mut attached = Command::new(env!("CARGO_BIN_EXE_haider"));
    configure_test_home(&mut attached, &incumbent.profile);
    let output = attached
        .args(["run", "--provider", "fake", "--jsonl", "hello"])
        .env("HAIDER_PROFILE_DIR", &incumbent.profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1")
        .env("HAIDER_TEST_FAKE_PROVIDER", DEFAULT_FAKE_SCRIPT)
        .output()
        .expect("attached one-shot exits");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(live_daemon_pid(&incumbent.profile), pid);
    assert!(process_is_alive(pid));
    assert!(endpoint.exists());
    wait_for_profile_lock(&incumbent.profile, false);
    terminate_daemon_pid_checked(pid).expect("stop incumbent fixture");
}

/// MUTATION CHECK: drop the profile-default fallback, restore catalog-first
/// substitution, restore the custom summary membership filter, bypass the
/// selector path, treat stale advisory metadata as authoritative, or restore
/// implicit discovery during selection. The wire model must remain verbatim,
/// ordinary selections make no discovery request, and an explicitly refreshed
/// 404 remains selectable uncertainty without a second implicit fetch.
#[test]
fn configured_custom_model_reaches_chat_wire_verbatim_despite_catalog() {
    const CATALOG: &[u8] =
        br#"{"object":"list","data":[{"id":"canonical-other","object":"model"}]}"#;
    match TcpListener::bind("127.0.0.1:0") {
        Ok(listener) => drop(listener),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("local loopback listeners are sandbox-denied; host proxy pin skipped");
            return;
        }
        Err(error) => panic!("probe compatible proxy bind: {error}"),
    }

    let (unqualified, unqualified_discoveries) = run_custom_model_wire_case(
        "deepseek-v4-flash",
        None,
        &["canonical-other"],
        Some(CATALOG),
    );
    assert_eq!(unqualified["model"], "deepseek-v4-flash");
    assert_eq!(unqualified_discoveries, 0);

    let (qualified, qualified_discoveries) = run_custom_model_wire_case(
        "bench-proxy/deepseek-v4-flash",
        None,
        &["canonical-other"],
        Some(CATALOG),
    );
    assert_eq!(qualified["model"], "deepseek-v4-flash");
    assert_eq!(qualified_discoveries, 0);

    let (explicit, explicit_discoveries) = run_custom_model_wire_case(
        "bench-proxy/deepseek-v4-flash",
        Some("explicit-wire-model"),
        &["canonical-other"],
        Some(CATALOG),
    );
    assert_eq!(explicit["model"], "explicit-wire-model");
    assert_eq!(explicit_discoveries, 0);

    let (no_catalog, no_catalog_discoveries) = run_custom_model_wire_case(
        "bench-proxy/deepseek-v4-flash",
        None,
        &["canonical-other"],
        None,
    );
    assert_eq!(no_catalog["model"], "deepseek-v4-flash");
    assert_eq!(no_catalog_discoveries, 1);
}

/// MUTATION CHECK: make print depend on a TTY/TERM, leak progress to stdout,
/// omit the one trailing LF, or put the final response on stderr. Expected
/// RUNTIME failure: redirected subprocess bytes differ from this exact split.
#[test]
fn run_default_print_is_exact_under_redirected_no_term_io() {
    let mut out = haider()
        .args(["run", "--provider", "fake", "hello"])
        .env_remove("TERM")
        .stdin(Stdio::null())
        .output()
        .expect("binary runs");
    // Bounded retry for the transient class ONLY: under full-gate load the
    // autospawned daemon can miss its startup deadline (exit 69). A real
    // print-contract regression exits differently and never retries.
    if out.status.code() == Some(69) {
        out = haider()
            .args(["run", "--provider", "fake", "hello"])
            .env_remove("TERM")
            .stdin(Stdio::null())
            .output()
            .expect("binary runs");
    }
    assert!(
        out.status.success(),
        "exit {:?}, stderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"fake response: hello\n");
    let stderr = String::from_utf8(out.stderr).expect("utf8 stderr");
    assert!(stderr.starts_with("session "));
    assert_eq!(stderr.lines().count(), 1);
}

#[test]
fn run_jsonl_accepts_explicit_fake_provider_and_model() {
    let mut out = haider()
        .args([
            "run",
            "--jsonl",
            "--provider",
            "fake",
            "--model",
            "fixture-model",
            "hello",
        ])
        .output()
        .expect("binary runs");
    // Bounded retry for the transient class ONLY (exit 69 = the autospawned
    // daemon missed its startup deadline under full-gate load).
    if out.status.code() == Some(69) {
        out = haider()
            .args([
                "run",
                "--jsonl",
                "--provider",
                "fake",
                "--model",
                "fixture-model",
                "hello",
            ])
            .output()
            .expect("binary runs");
    }
    assert!(
        out.status.success(),
        "exit {:?}, stderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let envelopes = parse_jsonl(&out.stdout);
    assert_eq!(
        envelopes.last().map(typed),
        Some(Some(EventPayload::RunState(RunState::Done)))
    );
}

/// MUTATION CHECK: restore the parser's closed provider allowlist or reject
/// before session.create. Expected RUNTIME failure: the process returns usage
/// 2 instead of the daemon's typed create refusal and protocol exit.
#[test]
fn unknown_run_provider_surfaces_daemon_create_refusal() {
    let out = haider()
        .args([
            "run",
            "--output",
            "json",
            "--provider",
            "unknown",
            "--model",
            "fixture-model",
            "hello",
        ])
        .output()
        .expect("binary runs");

    assert_eq!(out.status.code(), Some(76));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("refusal JSON");
    assert_eq!(value["error"]["code"], "invalid_argument");
    assert_eq!(value["provider"], "unknown");
    assert_eq!(value["model"], "fixture-model");
    assert!(String::from_utf8_lossy(&out.stderr).contains("unsupported session provider"));
}

/// MUTATION CHECK: serialize the profile-global default as though it were a
/// failed session's binding. Expected failure: the pre-acceptance envelope
/// claims the packaged model even though no session supplied that fact.
#[test]
fn flagless_run_without_an_active_account_exits_65_with_remedy() {
    let out = haider()
        .args(["run", "hello", "--output", "json"])
        .output()
        .expect("binary runs");

    assert_eq!(out.status.code(), Some(65));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("error JSON");
    assert_eq!(value["error"]["code"], "no_active_account");
    assert!(value["provider"].is_null());
    assert!(value["model"].is_null());
    let packaged_model = haider_client::PACKAGED_DEFAULT_MODEL.as_bytes();
    assert!(
        !out.stdout
            .windows(packaged_model.len())
            .any(|window| window == packaged_model)
            && !out
                .stderr
                .windows(packaged_model.len())
                .any(|window| window == packaged_model),
        "a pre-session failure must not leak the global model as a session binding"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("no_active_account"));
    assert!(stderr.contains("remedy:"));
    assert!(stderr.contains("TUI"));
}

#[test]
fn anthropic_missing_credential_exits_65_without_network_access() {
    // Hermetic profile: without this the test inherits the developer's
    // real ~/.haider (real credentials would defeat the missing-key law).
    let profile_parent = tempfile::tempdir().expect("temporary CLI profile parent");
    // One bounded retry: under full-gate load the cold daemon spawn can
    // miss the startup deadline (exit 69 = unavailable) before the
    // credential law is even reachable. The law under test is the 65
    // classification, not spawn latency.
    let profile = profile_parent.path().join("profile");
    let mut command = haider();
    // `HaiderCommand` owns daemon cleanup. Keep its cleanup identity aligned
    // with this test's explicit profile instead of leaking the real daemon
    // while trying to terminate the helper's unused throwaway profile.
    command.profile = profile.clone();
    configure_test_home(&mut command, &profile);
    command
        .env("HAIDER_PROFILE_DIR", &profile)
        .args([
            "run",
            "--jsonl",
            "--provider",
            "anthropic",
            "--model",
            "claude-sonnet-5",
            "hello",
        ])
        .env_remove("HAIDER_TEST_FAKE_PROVIDER")
        .env_remove("HAIDER_ANTHROPIC_API_KEY");
    let mut out = None;
    for _ in 0..2 {
        let attempt = command.output().expect("binary runs");
        let unavailable = attempt.status.code() == Some(69);
        out = Some(attempt);
        if !unavailable {
            break;
        }
    }
    let out = out.expect("at least one attempt ran");

    assert_eq!(
        out.status.code(),
        Some(65),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("provider_unavailable"));
    assert!(stderr.contains("no credential"));
    // Known missing credentials now refuse before durable session admission.
    // Keep the provider exit category and verify that no journal was invented.
    let rows = String::from_utf8(out.stdout.clone())
        .expect("JSONL UTF-8")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("error JSONL"))
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["event"], "error");
    assert_eq!(rows[0]["stage"], "bootstrap");
    assert_eq!(rows[0]["error"]["code"], "provider_unavailable");
    assert_eq!(rows[0]["error"]["retryable"], false);
    let database =
        rusqlite::Connection::open(profile.join("store.sqlite")).expect("profile database");
    let sessions: i64 = database
        .query_row("SELECT count(*) FROM sessions", [], |row| row.get(0))
        .expect("session count");
    assert_eq!(sessions, 0, "refusal must precede durable session creation");
}

#[test]
fn sequential_ephemeral_cli_runs_advance_profile_owned_worker_generations() {
    ensure_haiderd_present();
    let profile_parent = tempfile::tempdir().expect("temporary CLI profile parent");
    let profile = profile_parent.path().join("profile");
    let run = |prompt: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_haider"));
        configure_test_home(&mut command, &profile);
        command
            .args(["run", "--provider", "fake", "--jsonl", prompt])
            .env("HAIDER_PROFILE_DIR", &profile)
            .env("HAIDER_DISCOVERY_DISABLED", "1")
            .env("HAIDER_TEST_FAKE_PROVIDER", DEFAULT_FAKE_SCRIPT)
            .env("HAIDER_RUN_DAEMON_IDLE_TTL_MS", "0")
            .output()
            .expect("binary runs")
    };

    let first_output = run("first process");
    assert!(
        first_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first_output.stderr)
    );
    let first = parse_jsonl(&first_output.stdout);
    let first_generation = first[0].worker_generation;
    assert!(
        first
            .iter()
            .all(|envelope| envelope.worker_generation == first_generation)
    );
    assert!(daemon_pid(&profile).is_none());
    #[cfg(unix)]
    wait_for_profile_lock(&profile, true);
    let second_output = run("restarted process");
    assert!(
        second_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&second_output.stderr)
    );
    let second = parse_jsonl(&second_output.stdout);
    let second_generation = second[0].worker_generation;
    assert!(
        second
            .iter()
            .all(|envelope| envelope.worker_generation == second_generation)
    );
    assert!(
        second_generation > first_generation,
        "CLI reused profile generation {first_generation}"
    );
    assert!(daemon_pid(&profile).is_none());
}

/// Runs `haider` with ONE bounded retry when the autospawned daemon misses
/// its startup deadline under full-gate load (exit 69) — the transient
/// class only; real failures surface with stderr on the caller's assert.
fn haider_with_boot_retry(args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
    let mut command = haider();
    command.args(args);
    for (key, value) in envs {
        command.env(key, value);
    }
    output_with_boot_retry(&mut command)
}

fn output_with_boot_retry(command: &mut Command) -> std::process::Output {
    let out = bounded_output(command, None);
    if out.status.code() == Some(69) {
        bounded_output(command, None)
    } else {
        out
    }
}

fn haider_with_stdin_boot_retry(args: &[&str], input: &[u8]) -> std::process::Output {
    let run = || {
        let mut command = haider();
        command.args(args);
        bounded_output(&mut command, Some(input))
    };
    let out = run();
    if out.status.code() == Some(69) {
        run()
    } else {
        out
    }
}

const CLI_PROCESS_DEADLINE: Duration = Duration::from_secs(60);

fn bounded_output(command: &mut Command, input: Option<&[u8]>) -> std::process::Output {
    bounded_output_with_deadline(command, input, CLI_PROCESS_DEADLINE)
}

fn bounded_output_with_deadline(
    command: &mut Command,
    input: Option<&[u8]>,
    process_deadline: Duration,
) -> std::process::Output {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("bounded binary starts");
    let mut child_stdout = child.stdout.take().expect("piped child stdout");
    let mut child_stderr = child.stderr.take().expect("piped child stderr");
    let stdout_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        child_stdout
            .read_to_end(&mut bytes)
            .map(|_| bytes)
            .expect("read bounded child stdout")
    });
    let stderr_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        child_stderr
            .read_to_end(&mut bytes)
            .map(|_| bytes)
            .expect("read bounded child stderr")
    });
    if let Some(input) = input {
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(input)
            .expect("write prompt stdin");
    }
    let deadline = Instant::now() + process_deadline;
    loop {
        match child.try_wait().expect("inspect bounded binary") {
            Some(status) => {
                return std::process::Output {
                    status,
                    stdout: stdout_reader.join().expect("join stdout reader"),
                    stderr: stderr_reader.join().expect("join stderr reader"),
                };
            }
            None if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            None => {
                let _ = child.kill();
                let status = child.wait().expect("reap timed-out binary");
                let output = std::process::Output {
                    status,
                    stdout: stdout_reader.join().expect("join timed-out stdout reader"),
                    stderr: stderr_reader.join().expect("join timed-out stderr reader"),
                };
                panic!(
                    "binary exceeded {process_deadline:?}; stderr: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }
}

#[test]
fn run_jsonl_exits_65_when_fake_provider_errors() {
    let out = haider_with_boot_retry(
        &["run", "--provider", "fake", "--jsonl", "hello"],
        &[(
            "HAIDER_TEST_FAKE_PROVIDER",
            r#"[{"step":"malformed_frame"}]"#,
        )],
    );
    assert_eq!(
        out.status.code(),
        Some(65),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let envelopes = parse_jsonl(&out.stdout);
    assert_eq!(
        envelopes.last().map(typed),
        Some(Some(EventPayload::RunState(RunState::Errored)))
    );
}

#[cfg(debug_assertions)]
#[test]
fn run_jsonl_usage_limit_parks_resumes_and_records_final_wait() {
    let body = serde_json::json!({
        "error": {
            "code": "usage_limit_reached",
            "resets_in_seconds": 1,
            "eligible_promo": {"kind": "credit"}
        }
    })
    .to_string();
    let script = serde_json::json!([
        {"step":"replay_http_error","family":"openai","status":429,"body":body},
        {"step":"emit_text","text":"resumed successfully"},
        {"step":"finish","reason":"end_turn"}
    ])
    .to_string();
    let out = haider_with_boot_retry(
        &[
            "run",
            "--provider",
            // The injected transport uses a maintained model's declared
            // limits so quota dispatch has valid current catalog facts.
            "openai-oauth",
            "--model",
            "gpt-5.6-sol",
            "--jsonl",
            "park and resume",
        ],
        &[("HAIDER_TEST_FAKE_PROVIDER", &script)],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let envelopes = parse_jsonl(&out.stdout);
    let parked = envelopes
        .iter()
        .find_map(|envelope| match typed(envelope) {
            Some(EventPayload::RunParked(parked)) => Some(parked),
            _ => None,
        })
        .expect("parked event");
    assert_eq!(parked.provider, "openai-oauth");
    assert!(parked.until_ms.is_some());
    assert!(parked.credit_offer);
    let resumed = envelopes
        .iter()
        .find_map(|envelope| match typed(envelope) {
            Some(EventPayload::RunResumed(resumed)) => Some(resumed),
            _ => None,
        })
        .expect("resumed event");
    assert_eq!(resumed.until_ms, parked.until_ms);
    assert_eq!(resumed.window, parked.window);
    assert_eq!(resumed.source, parked.source);
    assert_eq!(resumed.account, parked.account);
    assert_eq!(
        envelopes.last().map(typed),
        Some(Some(EventPayload::RunState(RunState::Done)))
    );
    let final_line: serde_json::Value = serde_json::from_slice(
        out.stdout
            .split(|byte| *byte == b'\n')
            .rfind(|line| !line.is_empty())
            .expect("final line"),
    )
    .expect("final JSON");
    assert_eq!(final_line["schema"], "haider.run.v1");
    assert_eq!(final_line["limit_waits"].as_array().map(Vec::len), Some(1));
    assert_eq!(final_line["limit_waits"][0]["credit_offer"], true);
}

#[cfg(debug_assertions)]
#[test]
fn run_jsonl_no_limit_wait_preserves_typed_failure_with_reset() {
    let body = serde_json::json!({"error":{"code":"usage_limit_reached","resets_in_seconds":3}})
        .to_string();
    let script = serde_json::json!([
        {"step":"replay_http_error","family":"openai","status":429,"body":body}
    ])
    .to_string();
    let out = haider_with_boot_retry(
        &[
            "run",
            "--provider",
            "fake",
            "--no-limit-wait",
            "--jsonl",
            "fail at limit",
        ],
        &[("HAIDER_TEST_FAKE_PROVIDER", &script)],
    );
    assert!(!out.status.success());
    let envelopes = parse_jsonl(&out.stdout);
    assert!(
        !envelopes
            .iter()
            .any(|envelope| matches!(typed(envelope), Some(EventPayload::RunParked(_))))
    );
    assert_eq!(
        envelopes.last().map(typed),
        Some(Some(EventPayload::RunState(RunState::Errored)))
    );
    let final_line: serde_json::Value = serde_json::from_slice(
        out.stdout
            .split(|byte| *byte == b'\n')
            .rfind(|line| !line.is_empty())
            .expect("final line"),
    )
    .expect("final JSON");
    assert!(
        final_line["error"]["presentation"]["reset_at_ms"].is_u64(),
        "{final_line}"
    );
}

#[test]
fn task_outcome_real_cli_distinguishes_typed_failure_from_failure_text() {
    let cases = [
        (
            r#"[{"step":"emit_text","text":"{\"status\":\"FAILURE\",\"category\":\"scripted\"}"},{"step":"finish","reason":"end_turn"}]"#,
            0,
        ),
        (
            r#"[{"step":"emit_tool_call","call_id":"discover-outcome","name":"list_tools","args":{"filter":"todo_write,task_outcome"}},{"step":"finish","reason":"tool_use"},{"step":"emit_tool_call","call_id":"outcome-1","name":"task_outcome","args":{"status":"failure","reason":"Required input is unavailable"}},{"step":"finish","reason":"tool_use"}]"#,
            1,
        ),
    ];
    for (script, exit) in cases {
        let out = haider_with_boot_retry(
            &["run", "--provider", "fake", "--jsonl", "report result"],
            &[("HAIDER_TEST_FAKE_PROVIDER", script)],
        );
        assert_eq!(
            out.status.code(),
            Some(exit),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let envelopes = parse_jsonl(&out.stdout);
        let terminal = envelopes.last().expect("durable terminal");
        eprintln!(
            "task outcome CLI exit {exit}; terminal: {}",
            terminal.payload
        );
        assert_eq!(envelopes.iter().filter(|event| matches!(typed(event), Some(EventPayload::RunState(state)) if state.is_terminal())).count(), 1);
        if exit == 1 {
            assert_eq!(
                typed(terminal),
                Some(EventPayload::RunState(RunState::Errored))
            );
            assert!(matches!(
                typed(&envelopes[envelopes.len() - 2]),
                Some(EventPayload::RunFailed {
                    code: ErrorCode::TaskFailed,
                    retryable: false,
                    ..
                })
            ));
            assert_eq!(
                terminal.payload["task_outcome"],
                serde_json::json!({"status":"failure", "reason":"Required input is unavailable"})
            );
            assert_eq!(terminal.payload["task_outcome_version"], 1);
        } else {
            assert_eq!(
                typed(terminal),
                Some(EventPayload::RunState(RunState::Done))
            );
            assert!(terminal.payload.get("task_outcome").is_none());
        }
    }
}

#[test]
fn run_jsonl_bounded_rate_limit_exhaustion_is_one_provider_terminal() {
    const RUN_BUDGET_MS: u64 = 10_000;
    const RETRY_AFTER_MS: u64 = 15_000;
    let provider_margin_ms =
        u64::try_from(haider_provider::PROVIDER_DEADLINE_SAFETY_MARGIN.as_millis())
            .expect("provider margin fits u64 milliseconds");
    let admission_margin_ms = provider_margin_ms.saturating_mul(2);
    // Registry #94: the first 15s Retry-After plus two 1s provider margins
    // requires 17s, exactly 7s more than this 10s run budget. The derived gap
    // keeps daemon bootstrap, the fake response, and admission refusal away
    // from the request-open cutoff under realistic CI load.
    assert_eq!(RETRY_AFTER_MS + admission_margin_ms - RUN_BUDGET_MS, 7_000);
    let script = serde_json::to_string(&vec![
        serde_json::json!({
            "step": "error",
            "kind": "rate_limited",
            "message": "transient",
            "retry_after_ms": RETRY_AFTER_MS,
        });
        6
    ])
    .expect("fake rate-limit ladder serializes");
    let run_timeout = format!("{RUN_BUDGET_MS}ms");
    let out = haider_with_boot_retry(
        &[
            "run",
            "--provider",
            "fake",
            "--jsonl",
            "--timeout",
            &run_timeout,
            "hello",
        ],
        &[("HAIDER_TEST_FAKE_PROVIDER", &script)],
    );
    assert_eq!(
        out.status.code(),
        Some(EX_PROVIDER.into()),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let envelopes = parse_jsonl(&out.stdout);
    let failure_index = envelopes
        .iter()
        .position(|envelope| envelope.payload["type"] == "run_failed")
        .expect("bounded rate limit commits run_failed");
    assert_eq!(
        envelopes[failure_index].payload["code"],
        "provider_error",
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert_eq!(envelopes[failure_index].payload["retryable"], false);
    assert_eq!(
        envelopes[failure_index].payload["presentation"]["allowed_actions"],
        serde_json::json!(["none"])
    );
    assert_eq!(
        envelopes
            .iter()
            .filter(|envelope| envelope.payload.get("terminal_kind").is_some())
            .count(),
        1,
        "JSONL exposes exactly one typed terminal"
    );
    let terminal = envelopes.last().expect("typed terminal is last");
    assert_eq!(terminal.payload["type"], "run_state");
    assert_eq!(terminal.payload["state"], "errored");
    assert_eq!(terminal.payload["terminal_kind"], "provider_error");
    assert_eq!(terminal.payload["error_code"], "provider_error");
    assert_eq!(
        failure_index + 1,
        envelopes.len() - 1,
        "run_failed is adjacent to the typed terminal"
    );
}

#[test]
fn run_jsonl_cancelled_has_130_exit_and_terminal_envelope() {
    let out = haider_with_boot_retry(
        &["run", "--provider", "fake", "--jsonl", "hello"],
        &[(
            "HAIDER_TEST_FAKE_PROVIDER",
            r#"[{"step":"finish","reason":"cancelled"}]"#,
        )],
    );
    assert_eq!(
        out.status.code(),
        Some(130),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    let envelopes = parse_jsonl(&out.stdout);
    assert_eq!(
        envelopes.last().map(typed),
        Some(Some(EventPayload::RunState(RunState::Cancelled)))
    );
    let terminals = envelopes
        .iter()
        .filter(|envelope| envelope.payload.get("terminal_kind").is_some())
        .collect::<Vec<_>>();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0].payload["terminal_kind"], "cancellation");
}

#[test]
fn run_jsonl_timeout_has_one_distinct_timeout_terminal() {
    let mut run = haider();
    run.env("HAIDER_TEST_FAKE_PROVIDER", r#"[{"step":"hang"}]"#);
    let mut ready = Command::new(env!("CARGO_BIN_EXE_haider"));
    configure_test_home(&mut ready, &run.profile);
    ready
        .arg("--ready")
        .env("HAIDER_PROFILE_DIR", &run.profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1")
        // The daemon owns the fake provider, so the warm-up process must
        // install the same script before the timed client connects to it.
        .env("HAIDER_TEST_FAKE_PROVIDER", r#"[{"step":"hang"}]"#);
    let ready = output_with_boot_retry(&mut ready);
    assert!(
        ready.status.success(),
        "daemon warm-up stderr: {}",
        String::from_utf8_lossy(&ready.stderr)
    );

    // Registry #94: the 13s caller deadline leaves 10s for loaded-gate
    // scheduling/admission, the provider adapter's existing 1s terminal
    // delivery reserve, and 2s observing the deliberately hanging stream.
    // The harness's 60s subprocess bound also covers the existing 2s
    // terminal grace: 13 + 2 < 60.
    run.args([
        "run",
        "--provider",
        "fake",
        "hello",
        "--output",
        "jsonl",
        "--timeout",
        "13s",
    ]);
    let out = bounded_output(&mut run, None);
    assert_eq!(
        out.status.code(),
        Some(124),
        "stderr: {}; stdout: {}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    let envelopes = parse_jsonl(&out.stdout);
    assert!(
        envelopes
            .windows(2)
            .all(|pair| pair[1].seq == pair[0].seq + 1)
    );
    let terminals = envelopes
        .iter()
        .filter(|envelope| envelope.payload.get("terminal_kind").is_some())
        .collect::<Vec<_>>();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0].payload["terminal_kind"], "timeout");
    assert_eq!(terminals[0].payload["error_code"], "timeout");
    assert_jsonl_replay_raw_parity(&run, &out);
}

/// MUTATION CHECK: classify budget exhaustion as a generic failure, or emit
/// more than one terminal while rejecting an unpriceable provider request.
#[test]
fn run_jsonl_unknown_pricing_has_one_distinct_budget_terminal_and_exits_77() {
    let out = haider_with_boot_retry(
        &[
            "run",
            "--provider",
            "fake",
            "hello",
            "--output",
            "jsonl",
            "--max-cost",
            "0.000001",
        ],
        &[("HAIDER_TEST_FAKE_PROVIDER", DEFAULT_FAKE_SCRIPT)],
    );
    assert_eq!(
        out.status.code(),
        Some(i32::from(EX_BLOCKED)),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let envelopes = parse_jsonl(&out.stdout);
    assert!(
        envelopes
            .windows(2)
            .all(|pair| pair[1].seq == pair[0].seq + 1)
    );
    let terminals = envelopes
        .iter()
        .filter(|envelope| envelope.payload.get("terminal_kind").is_some())
        .collect::<Vec<_>>();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0].payload["terminal_kind"], "budget");
    assert_eq!(terminals[0].payload["error_code"], "budget_exhausted");
    let budget_facts = envelopes
        .iter()
        .filter(|envelope| envelope.payload["type"] == "run_budget_exhausted")
        .collect::<Vec<_>>();
    assert_eq!(budget_facts.len(), 1);
    assert_eq!(
        budget_facts[0].payload["decision"]["reason"]["type"],
        "pricing_unavailable"
    );
    assert_eq!(
        budget_facts[0].payload["decision"]["reason"]["provider"],
        "fake"
    );
    assert_eq!(
        budget_facts[0].payload["decision"]["reason"]["model"],
        "fake-model"
    );
    assert_eq!(budget_facts[0].payload["decision"]["spent"], 0);
    assert_eq!(
        budget_facts[0].payload["decision"]["projected"],
        serde_json::Value::Null
    );
    assert_eq!(budget_facts[0].payload["decision"]["cap"], 1);
}

/// MUTATION CHECK: let the later Cancelled terminal overwrite a wall-clock
/// timeout or emit a success object. Expected RUNTIME failure: exit is not
/// 124 or the v1 outcome/error stop reporting timeout.
#[test]
fn run_timeout_emits_timeout_json_and_exits_124() {
    let out = haider()
        .args([
            "run",
            "--provider",
            "fake",
            "hello",
            "--output",
            "json",
            "--timeout",
            "20ms",
        ])
        .env("HAIDER_TEST_FAKE_PROVIDER", r#"[{"step":"hang"}]"#)
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), Some(124));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("timeout JSON");
    assert_eq!(value["schema"], "haider.run.v1");
    assert_eq!(value["outcome"], "timeout");
    assert!(value["response"].is_null());
    assert_eq!(value["error"]["code"], "timeout");
}

#[test]
fn daemon_time_budget_exhaustion_is_typed_and_exits_77() {
    let out = haider_with_boot_retry(
        &[
            "run",
            "--provider",
            "fake",
            "--json",
            "--max-time",
            "20ms",
            "-p",
            "budget",
        ],
        &[("HAIDER_TEST_FAKE_PROVIDER", r#"[{"step":"hang"}]"#)],
    );
    assert_eq!(
        out.status.code(),
        Some(77),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("budget JSON");
    assert_eq!(value["outcome"], "errored");
    assert_eq!(value["error"]["code"], "budget_exhausted");
    assert_eq!(value["budget_exhausted"]["dimension"], "time");
    assert!(value["events"].as_array().is_some_and(|events| {
        events
            .iter()
            .any(|event| event["payload"]["type"] == "run_budget_exhausted")
    }));
}

#[test]
fn fast_final_usage_is_budget_checked_before_done() {
    let out = haider_with_boot_retry(
        &[
            "run",
            "--provider",
            "fake",
            "--json",
            "--max-tokens",
            "1000000",
            "-p",
            "budget",
        ],
        &[(
            "HAIDER_TEST_FAKE_PROVIDER",
            r#"[{"step":"emit_usage","usage":{"input":2000000,"output":0,"reasoning":0,"cached":0,"source":"locally_exact"}},{"step":"finish","reason":"end_turn"}]"#,
        )],
    );
    assert_eq!(
        out.status.code(),
        Some(77),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).expect("budget JSON");
    assert_eq!(value["error"]["code"], "budget_exhausted");
    assert_eq!(value["budget_exhausted"]["dimension"], "tokens");
    let states = value["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter_map(|event| {
            if event["payload"]["type"] == "run_state" {
                event["payload"]["state"].as_str()
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(states.last(), Some(&"errored"));
    assert!(!states.contains(&"done"));
}

/// §C MUTATION CHECK: invent an answer for a no-default request, park the
/// autonomous run, or stop after the rejected tool result. Expected RUNTIME
/// failure: an answer/menu wait appears, the typed rejection disappears, or
/// the provider does not receive its continuation turn.
#[test]
fn run_nonpermission_input_rejects_without_guessing_and_continues() {
    let script = r#"[
        {"step":"emit_request_input","call_id":"ask","kind":"question","title":"Need input"},
        {"step":"finish","reason":"tool_use"},
        {"step":"expect_tool_result","call_id":"ask"},
        {"step":"emit_text","text":"continued without invented input"},
        {"step":"finish","reason":"end_turn"}
    ]"#;
    let out = haider_with_boot_retry(
        &["run", "--provider", "fake", "hello", "--jsonl"],
        &[
            ("HAIDER_TEST_FAKE_PROVIDER", script),
            // Exercise autonomous-input rejection after explicit tool exposure.
            ("HAIDER_TOOL_EXPOSURE", "request_input"),
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let envelopes = parse_jsonl(&out.stdout);
    let rejection = envelopes
        .iter()
        .find_map(|envelope| match typed(envelope) {
            Some(EventPayload::ToolResult { call_id, result }) if call_id == "ask" => Some(result),
            _ => None,
        })
        .expect("request_input rejection");
    assert_eq!(
        rejection.status,
        haider_protocol::tool::ToolResultStatus::Rejected
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&rejection.preview)
            .expect("typed rejection JSON")["code"],
        "no_human_available"
    );
    assert!(!envelopes.iter().any(|envelope| matches!(
        typed(envelope),
        Some(EventPayload::RunState(RunState::InputRequired { .. }))
            | Some(EventPayload::MenuAnswered(_))
    )));
    assert_eq!(
        envelopes.last().map(typed),
        Some(Some(EventPayload::RunState(RunState::Done)))
    );
}

/// MUTATION CHECK: let the daemon parser raise turn-scope InvalidArgument or
/// omit the rejected result from provider context. The exact model-authored
/// fixture then exits 70/errored or the scripted provider rejects the missing
/// second request instead of reaching Done.
#[test]
fn run_model_tool_argument_shape_error_is_rejected_and_continues() {
    let script = r#"[
        {"step":"emit_tool_call","call_id":"bad-read","name":"fs_read","args":{"message":"..."}},
        {"step":"finish","reason":"tool_use"},
        {"step":"expect_tool_result","call_id":"bad-read"},
        {"step":"emit_text","text":"continued after correcting tool arguments"},
        {"step":"finish","reason":"end_turn"}
    ]"#;
    let out = haider_with_boot_retry(
        &["run", "--provider", "fake", "invalid tool args", "--jsonl"],
        &[("HAIDER_TEST_FAKE_PROVIDER", script)],
    );
    assert!(
        out.status.success(),
        "exit {:?}, stderr: {}; stdout: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );

    let envelopes = parse_jsonl(&out.stdout);
    let rejection = envelopes
        .iter()
        .find_map(|envelope| match typed(envelope) {
            Some(EventPayload::ToolResult { call_id, result }) if call_id == "bad-read" => {
                Some(result)
            }
            _ => None,
        })
        .expect("invalid fs_read arguments must emit a tool_result");
    assert_eq!(
        rejection.status,
        haider_protocol::tool::ToolResultStatus::Rejected
    );
    let preview: serde_json::Value =
        serde_json::from_str(&rejection.preview).expect("typed invalid-argument preview");
    assert_eq!(preview["status"], "rejected");
    assert_eq!(preview["error"]["kind"], "invalid_argument");
    assert_eq!(
        preview["error"]["message"],
        "tool argument `path` must be a non-empty string"
    );
    assert!(
        envelopes.iter().any(|envelope| matches!(
            typed(envelope),
            Some(EventPayload::Item(ItemEvent::Completed {
                item: TurnItem::AgentMessage { text },
                ..
            })) if text == "continued after correcting tool arguments"
        )),
        "the provider must receive a second model turn after the rejected result"
    );
    assert!(
        !envelopes
            .iter()
            .any(|envelope| matches!(typed(envelope), Some(EventPayload::RunFailed { .. })))
    );
    assert_eq!(
        envelopes.last().map(typed),
        Some(Some(EventPayload::RunState(RunState::Done)))
    );
    assert_eq!(
        envelopes.last().expect("done terminal envelope").payload["terminal_kind"],
        "success"
    );
}

/// MUTATION CHECK: allocate a second id while accumulating argument chunks,
/// omit the provider call id from completion/result, or skip one cursor. The
/// exact call/result join and the contiguous stream assertions then fail.
#[test]
fn run_jsonl_fragmented_tool_call_keeps_one_call_identity_and_cursor() {
    let workspace = tempfile::tempdir().expect("fragmented tool workspace");
    let script = r#"[
        {"step":"emit_tool_call_start","call_id":"fragmented-call","name":"fs_write"},
        {"step":"emit_tool_args_delta","call_id":"fragmented-call","fragment":"{\"path\":\"fragmented.txt\","},
        {"step":"emit_tool_args_delta","call_id":"fragmented-call","fragment":"\"content\":\"ok\"}"},
        {"step":"emit_tool_call_end","call_id":"fragmented-call"},
        {"step":"finish","reason":"tool_use"},
        {"step":"expect_tool_result","call_id":"fragmented-call"},
        {"step":"emit_text","text":"fragmented call completed"},
        {"step":"finish","reason":"end_turn"}
    ]"#;
    let out = haider()
        .current_dir(workspace.path())
        .args([
            "run",
            "--provider",
            "fake",
            "--allow-writes",
            "--jsonl",
            "fragmented tool",
        ])
        .env("HAIDER_TEST_FAKE_PROVIDER", script)
        .output()
        .expect("fragmented tool run");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let envelopes = parse_jsonl(&out.stdout);
    assert!(
        envelopes
            .windows(2)
            .all(|pair| pair[1].seq == pair[0].seq + 1)
    );

    let started = envelopes
        .iter()
        .find(|envelope| {
            envelope.payload["type"] == "item"
                && envelope.payload["event"] == "started"
                && envelope.payload["item"]["item"] == "tool_call"
        })
        .expect("tool-call start");
    let item_id = started.payload["item_id"]
        .as_str()
        .expect("started item id");
    assert_eq!(started.payload["item"]["call_id"], "fragmented-call");

    let deltas = envelopes
        .iter()
        .filter(|envelope| {
            envelope.payload["type"] == "item"
                && envelope.payload["event"] == "delta"
                && envelope.payload["delta"]["delta"] == "tool_args"
        })
        .collect::<Vec<_>>();
    assert!(
        !deltas.is_empty(),
        "fragmented provider arguments must retain an item-correlated delta"
    );
    assert!(
        deltas
            .iter()
            .all(|delta| delta.payload["item_id"] == item_id)
    );

    let completed = envelopes
        .iter()
        .find(|envelope| {
            envelope.payload["type"] == "item"
                && envelope.payload["event"] == "completed"
                && envelope.payload["item"]["item"] == "tool_call"
        })
        .expect("tool-call completion");
    assert_eq!(completed.payload["item_id"], item_id);
    assert_eq!(completed.payload["item"]["call_id"], "fragmented-call");
    assert_eq!(
        completed.payload["item"]["args"],
        serde_json::json!({"path": "fragmented.txt", "content": "ok"})
    );

    let result = envelopes
        .iter()
        .find(|envelope| envelope.payload["type"] == "tool_result")
        .expect("tool result");
    assert_eq!(result.payload["call_id"], "fragmented-call");
    assert_eq!(
        envelopes
            .iter()
            .filter(|envelope| envelope.payload.get("terminal_kind").is_some())
            .count(),
        1
    );
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("fragmented.txt"))
            .expect("tool wrote fragmented payload"),
        "ok"
    );
}

/// MUTATION CHECK: restore the old Ask-to-deny default, fail to persist/apply
/// the autonomous policy, or forge `PreAuthorized(UserTyped)`. Expected
/// RUNTIME failure: the unflagged write/exec does not happen or its durable
/// authorization verdict is not ordinary Allow.
#[test]
fn run_write_and_exec_permission_flags_journal_ordinary_allow() {
    let script = r#"[
        {"step":"emit_tool_call","call_id":"write-1","name":"fs_write","args":{"path":"created.txt","content":"ok"}},
        {"step":"finish","reason":"tool_use"},
        {"step":"expect_tool_result","call_id":"write-1"},
        {"step":"emit_text","text":"continued"},
        {"step":"finish","reason":"end_turn"}
    ]"#;

    let default_workspace = tempfile::tempdir().expect("default workspace");
    let default_run = haider()
        .current_dir(default_workspace.path())
        .args([
            "run",
            "--provider",
            "fake",
            "-p",
            "write",
            "--output",
            "json",
        ])
        .env("HAIDER_TEST_FAKE_PROVIDER", script)
        .output()
        .expect("default run");
    assert!(default_run.status.success());
    assert_eq!(
        std::fs::read_to_string(default_workspace.path().join("created.txt"))
            .expect("default write"),
        "ok"
    );
    let default_json: serde_json::Value =
        serde_json::from_slice(&default_run.stdout).expect("default JSON");
    assert_eq!(default_json["outcome"], "done");
    assert_eq!(
        default_json["permission_denials"].as_array().map(Vec::len),
        Some(0)
    );
    assert!(default_json["events"].as_array().is_some_and(|events| {
        events.iter().any(|event| {
            serde_json::from_value::<RawEnvelope>(event.clone())
                .ok()
                .and_then(|envelope| envelope.payload.decode_event().ok())
                .is_some_and(|payload| {
                    matches!(
                        payload,
                        EventPayload::Effect(EffectPhase::Authorized {
                            verdict: AuthorizationVerdict::Allow,
                            ..
                        })
                    )
                })
        })
    }));

    let allowed_workspace = tempfile::tempdir().expect("allowed workspace");
    let allowed = haider()
        .current_dir(allowed_workspace.path())
        .args([
            "run",
            "--provider",
            "fake",
            "write",
            "--jsonl",
            "--allow-writes",
        ])
        .env("HAIDER_TEST_FAKE_PROVIDER", script)
        .output()
        .expect("allowed run");
    assert!(allowed.status.success());
    assert_eq!(
        std::fs::read_to_string(allowed_workspace.path().join("created.txt"))
            .expect("allowed file"),
        "ok"
    );
    let envelopes = parse_jsonl(&allowed.stdout);
    assert!(envelopes.iter().any(|envelope| matches!(
        typed(envelope),
        Some(EventPayload::Effect(EffectPhase::Authorized {
            verdict: AuthorizationVerdict::Allow,
            ..
        }))
    )));
    assert!(!envelopes.iter().any(|envelope| matches!(
        typed(envelope),
        Some(EventPayload::Effect(EffectPhase::Authorized {
            verdict: AuthorizationVerdict::PreAuthorized { .. },
            ..
        }))
    )));

    let exec_workspace = tempfile::tempdir().expect("exec workspace");
    let exec_script = serde_json::json!([
        {
            "step": "emit_tool_call",
            "call_id": "exec-1",
            "name": "exec",
            "args": {
                "command": EXEC_WRITE_COMMAND,
                "cwd": exec_workspace.path().to_str().expect("UTF-8 exec workspace")
            }
        },
        {"step": "finish", "reason": "tool_use"},
        {"step": "expect_tool_result", "call_id": "exec-1"},
        {"step": "emit_text", "text": "continued"},
        {"step": "finish", "reason": "end_turn"}
    ])
    .to_string();
    let exec = haider()
        .current_dir(exec_workspace.path())
        .args(["run", "--provider", "fake", "-p", "execute", "--jsonl"])
        .env("HAIDER_TEST_FAKE_PROVIDER", &exec_script)
        .output()
        .expect("allowed exec run");
    assert!(exec.status.success());
    assert_eq!(
        std::fs::read_to_string(exec_workspace.path().join("exec-created.txt"))
            .expect("allowed exec file"),
        "ok"
    );
    let exec_envelopes = parse_jsonl(&exec.stdout);
    // On the run surface an exec tool call completes as its `tool_call`
    // item plus a bounded ToolResult whose preview carries the exit code —
    // the CommandExecution item belongs to the direct-shell and live-turn
    // RPC surfaces, not this stream.
    assert!(exec_envelopes.iter().any(|envelope| matches!(
        typed(envelope),
        Some(EventPayload::ToolResult { call_id, result })
            if call_id == "exec-1" && result.preview.contains("\"exit_code\":0")
    )));
    assert!(exec_envelopes.iter().any(|envelope| matches!(
        typed(envelope),
        Some(EventPayload::Effect(EffectPhase::Authorized {
            verdict: AuthorizationVerdict::Allow,
            ..
        }))
    )));
    assert!(!exec_envelopes.iter().any(|envelope| matches!(
        typed(envelope),
        Some(EventPayload::Effect(EffectPhase::Authorized {
            verdict: AuthorizationVerdict::PreAuthorized { .. },
            ..
        }))
    )));
}

/// `--read-only` is an explicit policy deny. The broker must journal its exact
/// reason, return a typed denial to the model, and refuse to report Done after
/// the model has observed that result.
#[test]
fn run_read_only_denial_is_typed_and_terminal() {
    let script = r#"[
        {"step":"emit_tool_call","call_id":"write-1","name":"fs_write","args":{"path":"created.txt","content":"no"}},
        {"step":"finish","reason":"tool_use"},
        {"step":"expect_tool_result","call_id":"write-1"},
        {"step":"emit_text","text":"write was refused"},
        {"step":"finish","reason":"end_turn"}
    ]"#;
    let workspace = tempfile::tempdir().expect("read-only workspace");
    let output = haider()
        .current_dir(workspace.path())
        .args([
            "run",
            "--provider",
            "fake",
            "-p",
            "write",
            "--read-only",
            "--output",
            "json",
        ])
        .env("HAIDER_TEST_FAKE_PROVIDER", script)
        .output()
        .expect("read-only run");
    assert_eq!(output.status.code(), Some(i32::from(EX_BLOCKED)));
    assert!(!workspace.path().join("created.txt").exists());
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).expect("read-only JSON");
    assert_eq!(result["outcome"], "errored");
    assert_eq!(result["error"]["code"], "permission_denied");
    assert!(
        result["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("write denied: run is --read-only"))
    );
    assert_eq!(
        result["permission_denials"][0]["notice"],
        "write denied: run is --read-only"
    );
    let events = result["events"].as_array().expect("events");
    assert!(events.iter().any(|event| {
        event["payload"]["type"] == "tool_result"
            && event["payload"]["result"]["reason"] == "write denied: run is --read-only"
            && event["payload"]["result"]["status"] == "rejected"
    }));
    assert!(events.iter().any(|event| {
        event["payload"]["type"] == "run_failed"
            && event["payload"]["code"] == "permission_denied"
            && event["payload"]["message"] == "write denied: run is --read-only"
    }));
    assert!(
        events.iter().any(|event| {
            event["payload"]["type"] == "item"
                && event["payload"]["event"] == "completed"
                && event["payload"]["item"]["item"] == "agent_message"
                && event["payload"]["item"]["text"] == "write was refused"
        }),
        "the model must receive the typed denial in a second provider request before the run terminalizes"
    );

    let exec_script = serde_json::json!([
        {
            "step": "emit_tool_call",
            "call_id": "exec-1",
            "name": "exec",
            "args": {
                "command": EXEC_WRITE_COMMAND,
                "cwd": workspace.path().to_str().expect("UTF-8 read-only workspace")
            }
        },
        {"step": "finish", "reason": "tool_use"},
        {"step": "expect_tool_result", "call_id": "exec-1"},
        {"step": "finish", "reason": "end_turn"}
    ])
    .to_string();
    let exec_output = haider()
        .current_dir(workspace.path())
        .args([
            "run",
            "--provider",
            "fake",
            "-p",
            "execute",
            "--read-only",
            "--output",
            "json",
        ])
        .env("HAIDER_TEST_FAKE_PROVIDER", exec_script)
        .output()
        .expect("read-only exec run");
    assert_eq!(exec_output.status.code(), Some(i32::from(EX_BLOCKED)));
    assert!(!workspace.path().join("exec-created.txt").exists());
    let exec_result: serde_json::Value =
        serde_json::from_slice(&exec_output.stdout).expect("read-only exec JSON");
    assert_eq!(exec_result["outcome"], "errored");
    assert_eq!(exec_result["error"]["code"], "permission_denied");
    assert!(exec_result["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("process execution denied: run is --read-only")));
    assert_eq!(
        exec_result["permission_denials"][0]["notice"],
        "process execution denied: run is --read-only"
    );
    assert!(
        exec_result["events"]
            .as_array()
            .expect("exec events")
            .iter()
            .any(|event| {
                event["payload"]["type"] == "tool_result"
                    && event["payload"]["result"]["reason"]
                        == "process execution denied: run is --read-only"
                    && event["payload"]["result"]["status"] == "rejected"
            })
    );
    assert!(
        exec_result["events"]
            .as_array()
            .expect("exec events")
            .iter()
            .any(|event| {
                event["payload"]["type"] == "run_failed"
                    && event["payload"]["code"] == "permission_denied"
                    && event["payload"]["message"] == "process execution denied: run is --read-only"
            })
    );

    let registry_script = r#"[
        {"step":"emit_tool_call","call_id":"register-1","name":"loom_register","args":{"kind":"agent_type"}},
        {"step":"finish","reason":"tool_use"},
        {"step":"expect_tool_result","call_id":"register-1"},
        {"step":"finish","reason":"end_turn"}
    ]"#;
    let registry_output = haider()
        .current_dir(workspace.path())
        .args([
            "run",
            "--provider",
            "fake",
            "-p",
            "register",
            "--read-only",
            "--output",
            "json",
        ])
        .env("HAIDER_TEST_FAKE_PROVIDER", registry_script)
        // Exercise the read-only permission gate for this configured capability.
        .env("HAIDER_TOOL_EXPOSURE", "loom_register")
        .output()
        .expect("read-only registry run");
    assert_eq!(registry_output.status.code(), Some(i32::from(EX_BLOCKED)));
    let registry_result: serde_json::Value =
        serde_json::from_slice(&registry_output.stdout).expect("read-only registry JSON");
    assert_eq!(registry_result["outcome"], "errored");
    assert!(registry_result["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("registry mutation denied: run is --read-only")));
    assert!(
        registry_result["events"]
            .as_array()
            .expect("registry events")
            .iter()
            .any(|event| {
                event["payload"]["type"] == "tool_result"
                    && event["payload"]["result"]["reason"]
                        == "registry mutation denied: run is --read-only"
                    && event["payload"]["result"]["status"] == "rejected"
            })
    );
    assert!(
        registry_result["events"]
            .as_array()
            .expect("registry events")
            .iter()
            .any(|event| {
                event["payload"]["type"] == "run_failed"
                    && event["payload"]["code"] == "permission_denied"
                    && event["payload"]["message"] == "registry mutation denied: run is --read-only"
            })
    );

    let transport_after_denial_script = r#"[
        {"step":"emit_tool_call","call_id":"write-transport","name":"fs_write","args":{"path":"transport-created.txt","content":"no"}},
        {"step":"finish","reason":"tool_use"},
        {"step":"expect_tool_result","call_id":"write-transport"},
        {"step":"error_with_retryability","kind":"transport","message":"provider failed after denial","retryable":false}
    ]"#;
    let transport_output = haider()
        .current_dir(workspace.path())
        .args([
            "run",
            "--provider",
            "fake",
            "-p",
            "write then fail",
            "--read-only",
            "--output",
            "json",
        ])
        .env("HAIDER_TEST_FAKE_PROVIDER", transport_after_denial_script)
        .output()
        .expect("read-only denial followed by provider failure");
    assert_eq!(transport_output.status.code(), Some(i32::from(EX_BLOCKED)));
    assert!(!workspace.path().join("transport-created.txt").exists());
    let transport_result: serde_json::Value =
        serde_json::from_slice(&transport_output.stdout).expect("read-only transport-failure JSON");
    assert_eq!(transport_result["outcome"], "errored");
    assert_eq!(transport_result["error"]["code"], "permission_denied");
    assert!(
        transport_result["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("write denied: run is --read-only"))
    );
    let transport_events = transport_result["events"]
        .as_array()
        .expect("transport events");
    assert!(transport_events.iter().any(|event| {
        event["payload"]["type"] == "run_failed"
            && event["payload"]["code"] == "permission_denied"
            && event["payload"]["message"] == "write denied: run is --read-only"
    }));
    assert!(
        !transport_events
            .iter()
            .any(|event| event["payload"]["type"] == "menu_opened")
    );
}

#[test]
fn run_jsonl_replays_every_envelope_to_a_slow_pipe_consumer() {
    let mut steps: Vec<_> = (0..500)
        .map(|index| serde_json::json!({"step":"emit_text","text":index.to_string()}))
        .collect();
    steps.push(serde_json::json!({"step":"finish","reason":"end_turn"}));
    let script = serde_json::to_string(&steps).expect("fixture serializes");
    let mut command = haider();
    let mut child = command
        .args(["run", "--provider", "fake", "--jsonl", "backpressure"])
        .env("HAIDER_TEST_FAKE_PROVIDER", script)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("binary starts");
    let mut stdout = child.stdout.take().expect("stdout pipe");
    let mut stderr = child.stderr.take().expect("stderr pipe");

    // Let the OS pipe fill before beginning consumption. This used to make
    // the bounded broadcast receiver lag and truncate the JSONL stream.
    thread::sleep(Duration::from_millis(250));
    let stdout_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).expect("read stdout");
        bytes
    });
    let stderr_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).expect("read stderr");
        bytes
    });

    // Cold daemon spawn + 500 provider rounds + drain on a loaded box
    // regularly exceeds 5s — the LAW is termination + complete replay,
    // not latency; the bound only guards a true wedge.
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll child") {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().expect("kill timed-out child");
            let _ = child.wait();
            panic!("slow-consumer run did not terminate");
        }
        thread::sleep(Duration::from_millis(10));
    };
    let stdout = stdout_reader.join().expect("stdout reader");
    let stderr = stderr_reader.join().expect("stderr reader");

    assert!(
        status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(stderr.is_empty());
    let envelopes = parse_jsonl(&stdout);
    assert!(
        envelopes
            .windows(2)
            .all(|pair| pair[1].seq == pair[0].seq + 1)
    );
    // Delta coalescing (v0.0.936 #25) makes the delta-envelope COUNT
    // provider-timing dependent, so the count is no longer a law. The law
    // this test owns is LOSSLESS replay under consumer lag: every journaled
    // envelope arrives (seq contiguity above) and no streamed byte is
    // dropped — the concatenated delta text and the completed item must
    // both carry all 500 fragments.
    let expected_text: String = (0..500).map(|index| index.to_string()).collect();
    let delta_text = envelopes
        .iter()
        .filter_map(|envelope| match typed(envelope) {
            Some(EventPayload::Item(ItemEvent::Delta {
                delta: ItemDelta::Text { text },
                ..
            })) => Some(text),
            _ => None,
        })
        .fold(String::new(), |mut output, text| {
            text.visit_strs(|segment| output.push_str(segment));
            output
        });
    assert!(!delta_text.is_empty(), "streamed deltas must journal");
    assert_eq!(delta_text, expected_text);
    assert!(envelopes.iter().any(|envelope| matches!(
        typed(envelope),
        Some(EventPayload::Item(ItemEvent::Completed {
            item: TurnItem::AgentMessage { ref text },
            ..
        })) if *text == expected_text
    )));
    assert_eq!(
        envelopes.last().map(typed),
        Some(Some(EventPayload::RunState(RunState::Done)))
    );
}

/// MIGRATION ORACLE: the former in-process store injection pinned an
/// Errored/StoreCorrupt JSONL terminal as nonzero 70 without a wait-forever
/// path. The one-shot fault now lives at the daemon worker-store boundary, so
/// this remains a real sibling-daemon CLI test without a second run authority.
///
/// MUTATION CHECK: remove the daemon fault/fallback, wait after the adjacent
/// terminal, or map StoreCorrupt to success/provider failure. Expected RUNTIME
/// failure: the bound fires, exit 70 changes, or the final two raw
/// envelopes are no longer RunFailed(StoreCorrupt) then Errored.
#[test]
fn jsonl_store_failure_emits_errored_and_returns_nonzero_without_hanging() {
    // Exit-69 boot-retry family (5th sibling, gate119): a cold daemon under
    // full-gate load can miss the startup deadline (exit 69 = unavailable)
    // before the injected fault is ever reachable. The law under test is the
    // 70/StoreCorrupt trail, not spawn latency — retry the unavailable case
    // once, exactly like the flagless-run credential law above.
    let mut outcome = None;
    for _ in 0..2 {
        let mut command = haider();
        let mut child = command
            .args(["run", "--provider", "fake", "store failure", "--jsonl"])
            .env("HAIDER_TEST_FAIL_NEXT_DONE_APPEND", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("binary starts");
        // Cold daemon spawn + turn + fault handling regularly exceeds 5s on a
        // loaded box — the LAW is termination + the typed trail, not latency.
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().expect("poll child") {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().expect("kill timed-out child");
                let _ = child.wait();
                panic!("store-failure run did not terminate");
            }
            thread::sleep(Duration::from_millis(10));
        };
        let mut stdout = Vec::new();
        child
            .stdout
            .take()
            .expect("stdout")
            .read_to_end(&mut stdout)
            .expect("read stdout");
        let mut stderr = Vec::new();
        child
            .stderr
            .take()
            .expect("stderr")
            .read_to_end(&mut stderr)
            .expect("read stderr");
        let unavailable = status.code() == Some(i32::from(EX_UNAVAILABLE));
        outcome = Some((status, stdout, stderr));
        if !unavailable {
            break;
        }
    }
    let (status, stdout, stderr) = outcome.expect("at least one attempt ran");

    assert_eq!(status.code(), Some(i32::from(EX_SOFTWARE)));
    let envelopes = parse_jsonl(&stdout);
    let terminal = envelopes
        .iter()
        .rev()
        .take(2)
        .map(typed)
        .collect::<Vec<_>>();
    assert_eq!(
        terminal,
        vec![
            Some(EventPayload::RunState(RunState::Errored)),
            Some(EventPayload::RunFailed {
                code: ErrorCode::StoreCorrupt,
                message: "injected terminal append failure".into(),
                retryable: false,
                presentation: Some(ErrorPresentation::new(
                    "store-corrupt",
                    "Haider could not complete the turn",
                    "injected terminal append failure",
                    ErrorScope::Turn,
                    [ErrorAction::None],
                )),
            }),
        ]
    );
    assert!(
        String::from_utf8_lossy(&stderr).contains("injected terminal append failure"),
        "stderr: {}",
        String::from_utf8_lossy(&stderr)
    );
}

fn result(outcome: HeadlessOutcome, failure: Option<HeadlessRunFailure>) -> HeadlessRunResult {
    HeadlessRunResult {
        terminal: None,
        session_id: SessionId::new("session-json"),
        run_id: RunId::new("run-json"),
        provider: "fake".into(),
        model: "fake-model".into(),
        attachments: Vec::new(),
        outcome,
        response: None,
        usage: None,
        events: HeadlessRunEvents::empty(RunId::new("run-json")),
        limit_waits: Vec::new(),
        budget_exhausted: None,
        replay: None,
        permission_denials: Vec::new(),
        failure,
        terminal_seq: Some(9),
        background_tasks_running: Vec::new(),
        provider_raw_detail_local: None,
    }
}

/// MUTATION CHECK: alter any stable exit mapping. Expected RUNTIME failure:
/// the corresponding table row differs, including denied-then-Done,
/// RunFailed provider codes, budget exhaustion, blocked input, timeout,
/// cancel, transport, and pre-acceptance RPC/daemon failures.
#[test]
fn run_exit_codes_are_table_driven() {
    let mut denied_done = result(HeadlessOutcome::Done, None);
    denied_done
        .permission_denials
        .push(HeadlessPermissionDenial {
            menu_id: "menu-1".into(),
            effect_summary: "write file".into(),
            notice: "permission_denied_by_headless_default".into(),
        });
    let terminal_cases = [
        (denied_done, 0),
        (
            result(
                HeadlessOutcome::Errored,
                Some(HeadlessRunFailure {
                    code: HeadlessFailureCode::Run(ErrorCode::ProviderError),
                    message: "provider".into(),
                    retryable: false,
                    presentation: None,
                }),
            ),
            EX_PROVIDER,
        ),
        (
            result(
                HeadlessOutcome::Errored,
                Some(HeadlessRunFailure {
                    code: HeadlessFailureCode::Run(ErrorCode::ProviderTimeout),
                    message: "provider timeout".into(),
                    retryable: true,
                    presentation: None,
                }),
            ),
            EX_PROVIDER,
        ),
        (result(HeadlessOutcome::Cancelled, None), EX_CANCELLED),
        (result(HeadlessOutcome::Timeout, None), EX_TIMEOUT),
        (
            result(
                HeadlessOutcome::Errored,
                Some(HeadlessRunFailure {
                    code: HeadlessFailureCode::Run(ErrorCode::BudgetExhausted),
                    message: "budget exhausted".into(),
                    retryable: false,
                    presentation: None,
                }),
            ),
            EX_BLOCKED,
        ),
        (
            result(
                HeadlessOutcome::InputRequired,
                Some(HeadlessRunFailure {
                    code: HeadlessFailureCode::Blocked(HeadlessBlockingReason::InputRequired),
                    message: "input".into(),
                    retryable: false,
                    presentation: None,
                }),
            ),
            EX_BLOCKED,
        ),
        (
            result(
                HeadlessOutcome::Errored,
                Some(HeadlessRunFailure {
                    code: HeadlessFailureCode::Run(ErrorCode::ProtocolMismatch),
                    message: "protocol".into(),
                    retryable: false,
                    presentation: None,
                }),
            ),
            EX_PROTOCOL,
        ),
        (
            result(
                HeadlessOutcome::Errored,
                Some(HeadlessRunFailure {
                    code: HeadlessFailureCode::Run(ErrorCode::PermissionDenied),
                    message: "permission".into(),
                    retryable: false,
                    presentation: None,
                }),
            ),
            EX_BLOCKED,
        ),
        (
            result(
                HeadlessOutcome::Errored,
                Some(HeadlessRunFailure {
                    code: HeadlessFailureCode::Run(ErrorCode::EffectUnknownOutcome),
                    message: "unknown effect".into(),
                    retryable: false,
                    presentation: None,
                }),
            ),
            EX_BLOCKED,
        ),
        (
            result(
                HeadlessOutcome::Errored,
                Some(HeadlessRunFailure {
                    code: HeadlessFailureCode::Run(ErrorCode::WorkflowUnfinished),
                    message: "workflow remains unfinished".into(),
                    retryable: false,
                    presentation: None,
                }),
            ),
            EX_BLOCKED,
        ),
        (
            result(
                HeadlessOutcome::Errored,
                Some(HeadlessRunFailure {
                    code: HeadlessFailureCode::Internal,
                    message: "internal".into(),
                    retryable: false,
                    presentation: None,
                }),
            ),
            EX_SOFTWARE,
        ),
    ];
    for (result, expected) in terminal_cases {
        assert_eq!(exit_code_for_result(&result), expected, "{result:?}");
    }

    let pre_accept_cases = [
        (
            HeadlessRunError::Rpc {
                stage: "session.create",
                code: "credential_missing".into(),
                message: "missing".into(),
                retryable: false,
            },
            EX_PROVIDER,
        ),
        (
            HeadlessRunError::Protocol {
                stage: "session.create",
                message: "wrong coordinates".into(),
            },
            EX_PROTOCOL,
        ),
        (
            HeadlessRunError::Ensure(EnsureError::Spawn {
                binary: PathBuf::from("haiderd"),
                message: "missing".into(),
            }),
            EX_UNAVAILABLE,
        ),
        (
            HeadlessRunError::Ensure(EnsureError::MissingFeatures {
                missing: std::collections::BTreeSet::from([
                    haider_rpc::FEATURE_SESSION_PERMISSION_OVERRIDES_V1.to_owned(),
                ]),
                daemon_version: "old".into(),
            }),
            EX_PROTOCOL,
        ),
        (
            HeadlessRunError::Transport {
                stage: "stream",
                reason: DisconnectReason::PeerClosed,
            },
            EX_IOERR,
        ),
        (
            HeadlessRunError::Rpc {
                stage: "turn.submit",
                code: "busy".into(),
                message: "busy".into(),
                retryable: true,
            },
            EX_SOFTWARE,
        ),
        (
            HeadlessRunError::Rpc {
                stage: "turn.submit",
                code: "timeout_before_acceptance".into(),
                message: "timeout".into(),
                retryable: true,
            },
            EX_TIMEOUT,
        ),
        (
            HeadlessRunError::Bootstrap {
                stage: "account.list",
                code: haider_client::ERROR_CODE_NO_ACTIVE_ACCOUNT,
                message: "no active daemon account is configured".into(),
                retryable: false,
            },
            EX_PROVIDER,
        ),
    ];
    for (error, expected) in pre_accept_cases {
        assert_eq!(exit_code_for_error(&error), expected, "{error}");
    }
    assert_eq!(EX_USAGE, 2);
}

/// MUTATION CHECK: change the manual parser's default, timeout bounds, or
/// flag propagation. Expected RUNTIME failure: one of these exact options or
/// usage errors changes.
#[test]
fn run_parser_pins_outputs_timeouts_and_permission_flags() {
    assert_eq!(
        parse_run_options(&["hello".into()]),
        Ok(RunOptions {
            session_id: None,
            prompt: "hello".into(),
            prompt_stdin: false,
            resume_run_id: None,
            action: RunAction::Execute,
            output: RunOutput::Print,
            timeout: None,
            read_only: false,
            allow_writes: true,
            allow_exec: true,
            auto_allow: true,
            trust_hooks: false,
            provider: None,
            model: None,
            attachments: Vec::new(),
            max_output_tokens: None,
            budget: haider_protocol::headless::RunBudgetV1::default(),
            seed: None,
        })
    );
    let parsed = parse_run_options(&[
        "hello".into(),
        "--output".into(),
        "json".into(),
        "--timeout".into(),
        "1500ms".into(),
        "--allow-writes".into(),
        "--allow-exec".into(),
        "--auto-allow".into(),
        "--trust-hooks".into(),
        "--provider".into(),
        "fake".into(),
        "--model".into(),
        "fixture".into(),
        "--attach".into(),
        "/tmp/one.png".into(),
        "--attach".into(),
        "/tmp/two.gif".into(),
    ])
    .expect("full options");
    assert_eq!(parsed.output, RunOutput::Json);
    assert_eq!(parsed.timeout, Some(Duration::from_millis(1500)));
    assert!(!parsed.read_only);
    assert!(parsed.allow_writes && parsed.allow_exec && parsed.auto_allow && parsed.trust_hooks);
    assert_eq!(
        parsed.provider.as_ref().map(ProviderSelection::as_str),
        Some("fake")
    );
    assert_eq!(parsed.model.as_deref(), Some("fixture"));
    assert_eq!(
        parsed.attachments,
        vec![PathBuf::from("/tmp/one.png"), PathBuf::from("/tmp/two.gif")]
    );
    let open_provider =
        parse_run_options(&["hello".into(), "--provider".into(), "openai-oauth".into()])
            .expect("provider names are daemon-owned");
    assert_eq!(
        open_provider
            .provider
            .as_ref()
            .map(ProviderSelection::as_str),
        Some("openai-oauth")
    );
    assert!(open_provider.model.is_none());
    assert!(
        parse_run_options(&["hello".into(), "--provider".into(), "anthropic".into(),]).is_ok(),
        "a provider's published default may supply the model"
    );
    assert_eq!(
        parse_run_options(&["--jsonl".into(), "hello".into()])
            .expect("legacy alias")
            .output,
        RunOutput::Jsonl
    );
    for invalid in ["0s", "86400001ms", "1.5s", "forever"] {
        assert!(
            parse_run_options(&["hello".into(), "--timeout".into(), invalid.into()]).is_err(),
            "{invalid} must be refused"
        );
    }
    let read_only = parse_run_options(&[
        "hello".into(),
        "--read-only".into(),
        "--allow-writes".into(),
    ])
    .expect("read-only takes policy precedence at dispatch");
    assert!(read_only.read_only);
    assert!(read_only.allow_writes);
}

#[test]
fn run_help_states_autonomous_default_and_explicit_denies() {
    let output = haider().args(["run", "--help"]).output().expect("run help");
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 help");
    assert!(stdout.contains("Haider permission prompts are allowed automatically"));
    assert!(stdout.contains("--read-only"));
    assert!(stdout.contains("provider lockdown remain enforced"));
}

#[test]
fn run_prompt_flag_and_stdin_have_identical_text() {
    let inline = parse_run_options(&["-p".into(), "same prompt".into()]).expect("inline prompt");
    let stdin = parse_run_options(&["-".into()]).expect("stdin prompt");
    assert_eq!(inline.prompt, "same prompt");
    assert!(!inline.prompt_stdin);
    assert!(stdin.prompt_stdin);
    assert_eq!(
        read_stdin_prompt_from(&b"same prompt\r\n"[..]).expect("stdin text"),
        inline.prompt
    );
}

#[test]
fn empty_prompt_flag_and_stdin_share_invalid_usage_exit() {
    let inline = haider_with_boot_retry(&["run", "--json", "-p", ""], &[]);
    let piped = haider_with_stdin_boot_retry(&["run", "--json", "-"], b"");
    assert_eq!(inline.status.code(), Some(i32::from(EX_USAGE)));
    assert_eq!(piped.status.code(), inline.status.code());
    for output in [inline, piped] {
        let value: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("invalid prompt JSON");
        assert_eq!(value["error"]["code"], "invalid_argument");
    }
}

/// B1 (973 output cap): the run flag contract. `--max-tokens` is the
/// cumulative run token budget exactly as in 0.0.972 (never a per-response
/// cap), `--max-output-tokens` is the per-response output budget, each is
/// single-valued, and the never-shipped `--max-total-tokens` spelling is not
/// accepted.
#[test]
fn run_parser_keeps_max_tokens_as_the_run_budget() {
    let parsed = parse_run_options(&["--max-tokens".into(), "1".into(), "-p".into(), "x".into()])
        .expect("run budget");
    assert_eq!(parsed.budget.max_tokens, Some(1));
    assert_eq!(parsed.max_output_tokens, None);
    let parsed = parse_run_options(&[
        "--max-output-tokens".into(),
        "12000".into(),
        "-p".into(),
        "x".into(),
    ])
    .expect("output budget");
    assert_eq!(parsed.budget.max_tokens, None);
    assert_eq!(parsed.max_output_tokens, Some(12_000));
    for args in [
        vec!["--max-output-tokens", "1", "--max-output-tokens", "2"],
        vec!["--max-tokens", "1", "--max-tokens", "2"],
        vec!["--max-output-tokens", "0"],
        vec!["--max-total-tokens", "1000"],
    ] {
        let mut args: Vec<String> = args.into_iter().map(String::from).collect();
        args.extend(["-p".to_owned(), "x".to_owned()]);
        assert!(parse_run_options(&args).is_err(), "{args:?}");
    }
}

#[test]
fn run_parser_pins_budgets_seed_and_lifecycle() {
    let parsed = parse_run_options(&[
        "--json".into(),
        "--start".into(),
        "--max-tokens".into(),
        "123".into(),
        "--max-output-tokens".into(),
        "456".into(),
        "--max-cost".into(),
        "0.125001".into(),
        "--max-time".into(),
        "2m".into(),
        "--seed".into(),
        "0".into(),
        "-p".into(),
        "ship".into(),
    ])
    .expect("headless controls");
    assert_eq!(parsed.action, RunAction::Start);
    assert_eq!(parsed.output, RunOutput::Json);
    // B1: `--max-tokens` keeps its 0.0.972 meaning (cumulative run budget);
    // the per-response output budget is `--max-output-tokens`.
    assert_eq!(parsed.budget.max_tokens, Some(123));
    assert_eq!(parsed.max_output_tokens, Some(456));
    assert_eq!(parsed.budget.max_cost_microusd, Some(125_001));
    assert_eq!(parsed.budget.max_time_ms, Some(120_000));
    assert_eq!(parsed.seed, Some(0));
    assert_eq!(
        parse_run_options(&["--status".into(), "run-1".into()])
            .expect("status")
            .action,
        RunAction::Status(RunId::new("run-1"))
    );
    assert!(parse_run_options(&["--status".into(), "--json".into()]).is_err());
    assert!(
        parse_run_options(&[
            "--status".into(),
            "run-1".into(),
            "--timeout".into(),
            "1s".into(),
        ])
        .is_err()
    );
    assert!(
        parse_run_options(&[
            "--replay".into(),
            "run-1".into(),
            "--timeout".into(),
            "1s".into(),
        ])
        .is_ok()
    );
    assert_eq!(
        parse_run_options(&["--replay".into(), "run-1".into()])
            .expect("default replay output")
            .output,
        RunOutput::Json
    );
    assert!(
        parse_run_options(&[
            "--replay".into(),
            "run-1".into(),
            "--output".into(),
            "print".into(),
        ])
        .is_err()
    );
    assert!(parse_run_options(&["--replay".into(), "run-1".into(), "--jsonl".into()]).is_err());
}

/// MUTATION CHECK: loosen the hooks grammar or drop the machine-readable list
/// flag. Expected RUNTIME failure: an exact dispatch below changes.
#[test]
fn hooks_parser_pins_list_trust_and_revoke_grammar() {
    assert_eq!(
        parse_hooks_command(&["list".into()]),
        Ok(HooksCommand::List { json: false })
    );
    assert_eq!(
        parse_hooks_command(&["list".into(), "--json".into()]),
        Ok(HooksCommand::List { json: true })
    );
    assert_eq!(
        parse_hooks_command(&["trust".into(), "a".repeat(64)]),
        Ok(HooksCommand::Trust {
            digest: "a".repeat(64)
        })
    );
    assert_eq!(
        parse_hooks_command(&["revoke".into(), "b".repeat(64)]),
        Ok(HooksCommand::Revoke {
            digest: "b".repeat(64)
        })
    );
    assert!(parse_hooks_command(&["list".into(), "--yaml".into()]).is_err());
}

/// MUTATION CHECK: reorder/remove a v1 field, omit nulls, add ANSI, or stop
/// writing exactly one LF after assistant text/JSON. Expected RUNTIME failure:
/// the byte golden or the fixed-key/null assertions change.
#[test]
fn print_and_json_outputs_pin_bytes_schema_and_nulls() {
    let mut done = result(HeadlessOutcome::Done, None);
    done.response = Some("final answer".into());
    let mut print = Vec::new();
    write_final(&mut print, RunOutput::Print, &done).expect("print");
    assert_eq!(print, b"final answer\n");

    let mut json = Vec::new();
    write_final(&mut json, RunOutput::Json, &done).expect("json");
    assert_eq!(
        String::from_utf8(json.clone()).expect("utf8"),
        "{\"schema\":\"haider.run.v1\",\"session_id\":\"session-json\",\"run_id\":\"run-json\",\"turn_id\":\"run-json\",\"provider\":\"fake\",\"model\":\"fake-model\",\"attachments\":{\"count\":0,\"refs\":[]},\"outcome\":\"done\",\"response\":\"final answer\",\"events\":[],\"provider_rounds\":[],\"limit_waits\":[],\"usage\":null,\"budget_exhausted\":null,\"replay\":null,\"permission_denials\":[],\"background_tasks_running\":[],\"error\":null}\n"
    );
    let value: serde_json::Value = serde_json::from_slice(&json).expect("v1 JSON");
    assert_eq!(value.as_object().expect("object").len(), 18);
    assert_eq!(value["turn_id"], value["run_id"]);
    assert_eq!(value["provider"], "fake");
    assert_eq!(value["model"], "fake-model");
    assert!(value["usage"].is_null());
    assert!(value["error"].is_null());

    let envelope = |seq, event_id: &str, payload: serde_json::Value| {
        serde_json::from_value::<RawEnvelope>(serde_json::json!({
            "schema_version": 1,
            "event_id": event_id,
            "seq": seq,
            "session_id": "session-json",
            "run_id": "run-json",
            "device_id": "device-json",
            "authority_epoch": 1,
            "worker_generation": 2,
            "committed_at_ms": 3,
            "render": {"ui": true, "durable": true, "prompt": "omit"},
            "payload": payload,
        }))
        .expect("fixed typed envelope")
    };
    let mut typed_stream = result(HeadlessOutcome::Done, None);
    typed_stream.events = HeadlessRunEvents::from_envelopes(
        RunId::new("run-json"),
        [
            envelope(
                7,
                "event-tool",
                serde_json::json!({
                    "type": "tool_result",
                    "call_id": "call-1",
                    "result": {"preview": "ok", "truncated": false, "status": "completed"},
                }),
            ),
            envelope(
                8,
                "event-usage",
                serde_json::json!({
                    "type": "usage",
                    "input": 10,
                    "output": 2,
                    "source": "provider_reported",
                    "normalized": {
                        "logical_input": 10,
                        "uncached_input": 6,
                        "cache_read_input": 4,
                        "cache_write_input": 3,
                        "billed_output": 2
                    }
                }),
            ),
        ],
    )
    .expect("fixture event ledger");
    let mut first = Vec::new();
    let mut second = Vec::new();
    write_final(&mut first, RunOutput::Json, &typed_stream).expect("first stable stream");
    write_final(&mut second, RunOutput::Json, &typed_stream).expect("second stable stream");
    assert_eq!(first, second, "the same journal summary is byte-stable");
    let stable: serde_json::Value = serde_json::from_slice(&first).expect("stable typed stream");
    assert_eq!(stable["events"][0]["payload"]["type"], "tool_result");
    assert_eq!(
        stable["events"][1]["payload"]["normalized"]["cache_read_input"],
        4
    );
    assert_eq!(
        stable["events"][1]["payload"]["normalized"]["cache_write_input"],
        3
    );

    // W-A decision 8 (additive): still-running background tasks are NAMED
    // in the v1 object — the daemon keeps ownership past the run.
    let mut with_tasks = result(HeadlessOutcome::Done, None);
    with_tasks
        .background_tasks_running
        .push(haider_client::HeadlessBackgroundTask {
            task_id: "task-cafe".into(),
            name: "watcher".into(),
        });
    let mut task_json = Vec::new();
    write_final(&mut task_json, RunOutput::Json, &with_tasks).expect("task JSON");
    let tasks: serde_json::Value = serde_json::from_slice(&task_json).expect("task object");
    assert_eq!(tasks["background_tasks_running"][0]["task_id"], "task-cafe");
    assert_eq!(tasks["background_tasks_running"][0]["name"], "watcher");

    done.permission_denials.push(HeadlessPermissionDenial {
        menu_id: "menu-json".into(),
        effect_summary: "run command".into(),
        notice: "permission_denied_by_headless_default".into(),
    });
    let mut denied_json = Vec::new();
    write_final(&mut denied_json, RunOutput::Json, &done).expect("denied JSON");
    let denied: serde_json::Value = serde_json::from_slice(&denied_json).expect("denied object");
    assert_eq!(denied["permission_denials"][0]["menu_id"], "menu-json");

    for outcome in [
        HeadlessOutcome::Errored,
        HeadlessOutcome::Cancelled,
        HeadlessOutcome::Timeout,
        HeadlessOutcome::InputRequired,
    ] {
        let failure = (outcome != HeadlessOutcome::Cancelled).then(|| HeadlessRunFailure {
            code: if outcome == HeadlessOutcome::InputRequired {
                HeadlessFailureCode::Blocked(HeadlessBlockingReason::InputRequired)
            } else if outcome == HeadlessOutcome::Timeout {
                HeadlessFailureCode::Timeout
            } else {
                HeadlessFailureCode::Run(ErrorCode::Internal)
            },
            message: "failure".into(),
            retryable: false,
            presentation: None,
        });
        let failed = result(outcome, failure);
        let mut bytes = Vec::new();
        write_final(&mut bytes, RunOutput::Json, &failed).expect("failure JSON");
        let (outcome_name, error) = match outcome {
            HeadlessOutcome::Errored => (
                "errored",
                r#"{"code":"internal","message":"failure","retryable":false}"#,
            ),
            HeadlessOutcome::Cancelled => ("cancelled", "null"),
            HeadlessOutcome::Timeout => (
                "timeout",
                r#"{"code":"timeout","message":"failure","retryable":false}"#,
            ),
            HeadlessOutcome::InputRequired => (
                "input_required",
                r#"{"code":"input_required","message":"failure","retryable":false}"#,
            ),
            HeadlessOutcome::Started | HeadlessOutcome::Done => {
                unreachable!("successful outcomes are covered separately")
            }
        };
        assert_eq!(
            String::from_utf8(bytes.clone()).expect("failure utf8"),
            format!(
                "{{\"schema\":\"haider.run.v1\",\"session_id\":\"session-json\",\"run_id\":\"run-json\",\"turn_id\":\"run-json\",\"provider\":\"fake\",\"model\":\"fake-model\",\"attachments\":{{\"count\":0,\"refs\":[]}},\"outcome\":\"{outcome_name}\",\"response\":null,\"events\":[],\"provider_rounds\":[],\"limit_waits\":[],\"usage\":null,\"budget_exhausted\":null,\"replay\":null,\"permission_denials\":[],\"background_tasks_running\":[],\"error\":{error}}}\n"
            )
        );
        let value: serde_json::Value = serde_json::from_slice(&bytes).expect("failure object");
        assert_eq!(value.as_object().expect("object").len(), 18);
        assert_eq!(value["turn_id"], value["run_id"]);
        assert!(value["response"].is_null());
        assert_eq!(
            value["error"].is_null(),
            outcome == HeadlessOutcome::Cancelled
        );
    }
}

/// MUTATION CHECK: trust a filename extension instead of file magic or omit
/// one supported image signature. Expected RUNTIME failure: a disguised PNG
/// is refused, or the invalid `.png` payload is accepted.
#[test]
fn attach_loader_sniffs_image_magic_not_extensions() {
    let directory = tempfile::tempdir().expect("attachment tempdir");
    for (name, bytes, expected_mime) in [
        ("jpeg.txt", vec![0xff, 0xd8, 0xff], "image/jpeg"),
        (
            "png.txt",
            vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
            "image/png",
        ),
        ("gif.txt", b"GIF89a".to_vec(), "image/gif"),
        (
            "webp.txt",
            [b"RIFF".as_slice(), &[0, 0, 0, 0], b"WEBP".as_slice()].concat(),
            "image/webp",
        ),
    ] {
        let disguised = directory.path().join(name);
        std::fs::write(&disguised, bytes).expect("write disguised image");
        let loaded = load_image_attachment(&disguised).expect("magic identifies image");
        assert_eq!(loaded.mime, expected_mime);
    }

    let false_extension = directory.path().join("not-an-image.png");
    std::fs::write(&false_extension, b"plain text").expect("write invalid image");
    let error = load_image_attachment(&false_extension).expect_err("extension is not trusted");
    assert!(matches!(
        error,
        HeadlessRunError::Attachment { ref code, .. }
            if code == "unsupported_attachment_type"
    ));
}

/// LAW (LA2 client half + LA3, G2): the text-file loader accepts UTF-8 with
/// an honest line count and a sanitized BASENAME, refuses non-UTF-8 with the
/// DISTINCT `unsupported_attachment_encoding` code, and refuses the 5 MiB
/// overrun with the same cap the image lane enforces.
///
/// MUTATION CHECK: drop the UTF-8 validation, reuse
/// `unsupported_attachment_type` for binary payloads, or carry the full path
/// as the name. Expected RUNTIME failure: the matching assertion below.
#[test]
fn attach_text_loader_validates_utf8_and_sanitizes_the_name() {
    let directory = tempfile::tempdir().expect("attachment tempdir");

    let text = directory.path().join("notes.md");
    std::fs::write(&text, "line one\nline two\nline three").expect("write text");
    let loaded = haider_client::load_text_attachment(&text).expect("UTF-8 text loads");
    assert_eq!(loaded.name, "notes.md", "basename only, never the path");
    assert_eq!(loaded.lines, 3);
    assert_eq!(loaded.bytes, b"line one\nline two\nline three");

    // Non-UTF-8 is the DISTINCT encoding refusal — never the image code.
    let binary = directory.path().join("blob.pdf");
    std::fs::write(&binary, [0xff, 0xfe, 0x00, 0x80, 0x81]).expect("write binary");
    let error = haider_client::load_text_attachment(&binary).expect_err("binary refused");
    assert!(matches!(
        error,
        HeadlessRunError::Attachment { ref code, ref message, .. }
            if code == "unsupported_attachment_encoding" && message.contains("not UTF-8")
    ));

    // Over the 5 MiB per-attachment cap: same bound as the image lane.
    let big = directory.path().join("big.txt");
    std::fs::write(&big, "a".repeat(5 * 1024 * 1024 + 1)).expect("write oversized");
    let error = haider_client::load_text_attachment(&big).expect_err("oversize refused");
    assert!(matches!(
        error,
        HeadlessRunError::Attachment { ref code, .. } if code == "attachment_too_large"
    ));

    // Control characters are stripped from the display name and the length
    // is capped at 120 characters.
    #[cfg(unix)]
    let weird = directory.path().join("a\u{7}b.txt");
    // NTFS refuses C0 control characters in a file name. U+0085 is still a
    // Rust control character, but it is a legal Windows filename, so this
    // exercises the exact same sanitizer law through the real loader.
    #[cfg(windows)]
    let weird = directory.path().join("a\u{85}b.txt");
    std::fs::write(&weird, "x").expect("write control-name file");
    let loaded = haider_client::load_text_attachment(&weird).expect("loads");
    assert_eq!(loaded.name, "ab.txt", "control characters stripped");
}

/// MUTATION CHECK: omit landed artifact refs/count from the additive JSON
/// result or serialize raw bytes. Expected RUNTIME failure: the exact
/// attachment object no longer contains only the stable CAS identities.
#[test]
fn run_json_reports_attachments_additively() {
    let mut attached = result(HeadlessOutcome::Done, None);
    attached.attachments = vec![
        ArtifactRef::new("blake3:first"),
        ArtifactRef::new("blake3:second"),
    ];
    let mut bytes = Vec::new();
    write_final(&mut bytes, RunOutput::Json, &attached).expect("attachment JSON");
    assert_eq!(
        String::from_utf8(bytes.clone()).expect("utf8"),
        "{\"schema\":\"haider.run.v1\",\"session_id\":\"session-json\",\"run_id\":\"run-json\",\"turn_id\":\"run-json\",\"provider\":\"fake\",\"model\":\"fake-model\",\"attachments\":{\"count\":2,\"refs\":[\"blake3:first\",\"blake3:second\"]},\"outcome\":\"done\",\"response\":null,\"events\":[],\"provider_rounds\":[],\"limit_waits\":[],\"usage\":null,\"budget_exhausted\":null,\"replay\":null,\"permission_denials\":[],\"background_tasks_running\":[],\"error\":null}\n"
    );
    let value: serde_json::Value = serde_json::from_slice(&bytes).expect("attachment object");
    assert_eq!(value["attachments"]["count"], 2);
    assert_eq!(
        value["attachments"]["refs"],
        serde_json::json!(["blake3:first", "blake3:second"])
    );
}

struct BrokenWriter;

impl std::io::Write for BrokenWriter {
    fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "closed consumer",
        ))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// MUTATION CHECK: swallow BrokenPipe or panic through print macros. Expected
/// RUNTIME failure: the injected output fault is no longer classified as the
/// deliberate exit-74 path.
#[test]
fn output_broken_pipe_is_a_typed_io_failure() {
    let mut done = result(HeadlessOutcome::Done, None);
    done.response = Some("answer".into());
    let error = write_final(BrokenWriter, RunOutput::Print, &done).expect_err("broken pipe");
    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    assert_eq!(EX_IOERR, 74);
}

fn parse_jsonl(output: &[u8]) -> Vec<RawEnvelope> {
    let text = String::from_utf8(output.to_vec()).expect("utf8");
    let mut lines = text.lines();
    let accepted: serde_json::Value =
        serde_json::from_str(lines.next().expect("accepted line")).expect("accepted JSONL line");
    assert_eq!(accepted["event"], "accepted");
    assert!(accepted["session_id"].is_string());
    assert!(accepted["head_seq"].is_u64());
    lines
        .filter_map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).expect("JSONL line");
            if value["schema"] == "haider.run.v1" {
                return None;
            }
            Some(serde_json::from_value(value).expect("RawEnvelope JSONL line"))
        })
        .collect()
}

/// Decodes a core payload, tolerating additive supplemental kinds (the
/// journal's forward-compat law: unknown `kind`s are DATA, never errors —
/// e.g. `project_instructions_loaded`). A payload without a string `kind`
/// is still a hard frame violation.
fn typed(envelope: &RawEnvelope) -> Option<EventPayload> {
    assert!(
        envelope
            .payload
            .get("type")
            .is_some_and(|kind| kind.is_string()),
        "payload frame lacks a string type tag: {}",
        envelope.payload
    );
    serde_json::from_value(envelope.payload.clone().into()).ok()
}

#[test]
fn tui_demo_with_piped_stdout_renders_plain() {
    let out = haider()
        .args(["tui", "--demo"])
        .output()
        .expect("binary runs");
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).expect("utf8");
    assert!(text.contains("❯ fix the failing boundary test in haider-store"));
    assert!(text.contains("✓ plan — 3/3 done"));
    assert!(
        text.lines()
            .last()
            .expect("status line")
            .starts_with("IDLE")
    );
}

#[test]
fn tui_demo_plain_flag_matches_piped_output() {
    let piped = haider()
        .args(["tui", "--demo"])
        .output()
        .expect("binary runs");
    let flagged = haider()
        .args(["tui", "--demo", "--plain", "--theme", "dark"])
        .output()
        .expect("binary runs");
    assert!(flagged.status.success());
    assert_eq!(piped.stdout, flagged.stdout, "plain output is theme-free");
}

#[test]
fn tui_without_demo_rejects_the_demo_only_plain_oracle() {
    // DIRECTED CHANGE (W3c3, report §6.3: "bare `haider` and `haider tui`
    // enter live mode"). This test used to pin "only `haider tui --demo` is
    // available until the daemon lands" — a law the keystone DELETES, so
    // pinning it would pin the pre-W3c3 world. The usage law that survives
    // is the one that still has meaning: `--plain` is the DEMO's
    // deterministic oracle and has no live counterpart, so asking for it
    // without `--demo` is a usage error (2), never a silent no-op that
    // leaves the user waiting for text that will never come.
    //
    // The live entry itself needs a daemon and is covered by
    // scripts/tui-probes/pty-probe-live.py, not by an exit-code assertion.
    let out = haider()
        .args(["tui", "--plain"])
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), Some(2));
    let out = haider()
        .args(["tui", "--nonsense"])
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), Some(2), "an unknown tui flag is usage");
}

#[test]
fn tui_rejects_bad_theme() {
    let out = haider()
        .args(["tui", "--demo", "--theme", "sepia"])
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn ordinary_session_submit_cli_and_stdin_alias_keep_one_native_session() {
    let fixture = haider();
    let profile = fixture.profile.clone();
    let workspace = profile.parent().expect("profile parent").join("workspace");
    let run = |args: &[&str], input: Option<&[u8]>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_haider"));
        configure_test_home(&mut command, &profile);
        command
            .current_dir(&workspace)
            .env("HAIDER_PROFILE_DIR", &profile)
            .env("HAIDER_DISCOVERY_DISABLED", "1")
            .env("HAIDER_TEST_FAKE_PROVIDER", DEFAULT_FAKE_SCRIPT)
            .env_remove("HAIDER_MODEL")
            .args(args);
        let output = bounded_output(&mut command, input);
        assert!(
            output.status.success(),
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("run JSON")
    };
    let first = run(
        &[
            "run",
            "--provider",
            "fake",
            "--output",
            "json",
            "first prompt",
        ],
        None,
    );
    let id = first["session_id"].as_str().expect("native session");
    let second = run(
        &["run", "--session", id, "--output", "json", "second prompt"],
        None,
    );
    let third = run(
        &["session", "submit", id, "--output", "json", "-"],
        Some(b"third prompt\n"),
    );
    let mut ids = std::collections::BTreeSet::new();
    let mut last_seq = 0;
    for result in [&first, &second, &third] {
        assert_eq!(result["session_id"], id);
        assert_eq!(result["outcome"], "done");
        assert_eq!(result["turn_id"], result["run_id"]);
        assert!(ids.insert(result["run_id"].as_str().expect("run id")));
        let events = result["events"].as_array().expect("events");
        assert!(
            events.first().expect("first event")["seq"]
                .as_u64()
                .expect("seq")
                > last_seq
        );
        last_seq = events.last().expect("last event")["seq"]
            .as_u64()
            .expect("seq");
    }
    assert!(
        third["events"].to_string().contains("third prompt"),
        "stdin text reached the journal"
    );
}

#[test]
fn ordinary_session_submission_is_separate_from_budget_resume() {
    let parsed = parse_run_options(&[
        "--session".into(),
        "native-id".into(),
        "--output".into(),
        "json".into(),
        "-".into(),
    ])
    .expect("session stdin");
    assert_eq!(parsed.session_id, Some(SessionId::new("native-id")));
    assert!(parsed.prompt_stdin);
    assert_eq!(parsed.resume_run_id, None);
    assert_eq!(parsed.output, RunOutput::Json);
    for flags in [
        vec!["--resume", "run-id"],
        vec!["--start"],
        vec!["--provider", "fake"],
        vec!["--model", "another"],
        vec!["--read-only"],
        vec!["--allow-exec"],
        vec!["--max-tokens", "10"],
        vec!["--max-output-tokens", "10"],
        vec!["--seed", "42"],
        vec!["--session", "duplicate"],
    ] {
        let mut args = vec!["--session".into(), "native-id".into(), "prompt".into()];
        args.extend(flags.into_iter().map(String::from));
        assert!(parse_run_options(&args).is_err(), "{args:?}");
    }
    for args in [
        vec!["--session"],
        vec!["--session", ""],
        vec!["--session", "--json"],
        vec!["--session", "native-id"],
    ] {
        assert!(
            parse_run_options(&args.into_iter().map(String::from).collect::<Vec<_>>()).is_err()
        );
    }
}

#[test]
fn default_request_budget_allows_more_than_sixty_four_provider_requests() {
    const TOOL_REQUESTS: usize = 65;
    let mut script = Vec::new();
    for ordinal in 1..=TOOL_REQUESTS {
        if ordinal > 1 {
            script.push(serde_json::json!({
                "step": "expect_tool_result", "call_id": format!("unbounded-{}", ordinal - 1)
            }));
        }
        script.push(serde_json::json!({
            "step": "emit_tool_call", "call_id": format!("unbounded-{ordinal}"),
            "name": "fs_read", "args": {"path": format!("part-{ordinal}.txt")}
        }));
        script.push(serde_json::json!({"step": "finish", "reason": "tool_use"}));
    }
    script.push(serde_json::json!({
        "step": "expect_tool_result", "call_id": format!("unbounded-{TOOL_REQUESTS}")
    }));
    script.push(serde_json::json!({
        "step": "emit_text", "text": "completed after sixty-six provider requests"
    }));
    script.push(serde_json::json!({"step": "finish", "reason": "end_turn"}));
    let script = serde_json::to_string(&script).expect("fake unbounded script");
    let mut command = haider();
    // Distinct productive reads: identical repeated calls would (correctly)
    // meet the repeated-tool-call loop guard instead of an unbounded count.
    for ordinal in 1..=TOOL_REQUESTS {
        std::fs::write(
            command
                .profile
                .parent()
                .expect("profile parent")
                .join(format!("workspace/part-{ordinal}.txt")),
            format!("retained fixture history part {ordinal}"),
        )
        .expect("workspace input");
    }
    command.env("HAIDER_TEST_FAKE_PROVIDER", script).args([
        "run",
        "--provider",
        "fake",
        "--read-only",
        "--output",
        "json",
        "--timeout",
        "45s",
        "complete beyond the retired default request cap",
    ]);
    let output = bounded_output_with_deadline(&mut command, None, CLI_PROCESS_DEADLINE);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("unbounded run JSON");
    assert_eq!(result["outcome"], "done");
    assert_eq!(
        result["response"],
        "completed after sixty-six provider requests"
    );
    let records = result["events"].as_array().expect("journal");
    assert!(
        !serde_json::to_string(records)
            .expect("records")
            .contains("provider_request_budget_v1"),
        "an omitted request policy must not synthesize budget events"
    );
}

/// Real 0.0.971 session/journal rows, read by the candidate daemon. Execute
/// its recovery command, verify the durable selection, and send the next turn
/// through the production HTTP adapter to a recording loopback provider.
/// MUTATION: restore the `run --session --model` hint. The advertised command
/// must then fail at runtime with usage exit 2, before any reselection.
#[test]
fn preupgrade_go_session_cli_recovery_reselects_before_any_provider_round() {
    use haider_accounts::{
        AccountStore, AuthMethod, CredentialAlias, CredentialDescriptor, CredentialStatus,
        FileVault, JsonFileStore, Vault,
    };
    const SESSION: &str = "session-6d3a6a6c6fd8bfdfdae2ee6a71694a4a";
    const MODEL: &str = "deepseek-v4-flash";
    let mut command = haider();
    let alias = CredentialAlias::new("preupgrade-recovery-code");
    let vault = FileVault::new(command.profile.join("vault"));
    // A legacy raw physical alias is read through ProfileVault's supported
    // fallback. This ephemeral profile contains only this synthetic sentinel.
    vault
        .put(&alias, b"SYNTHETIC_PREUPGRADE_RECOVERY_KEY")
        .expect("synthetic legacy key");
    let mut accounts =
        AccountStore::new(JsonFileStore::new(&command.profile)).expect("fixture accounts");
    accounts
        .add(CredentialDescriptor {
            alias: alias.clone(),
            provider: "haider-code".into(),
            base_url: None,
            auth_method: AuthMethod::ApiKey,
            identity: "synthetic recovery account".into(),
            status: CredentialStatus::Ok,
            active: true,
            label: None,
            account_identity: None,
            created_at_ms: None,
            incarnation: 0,
            credential_digest: None,
        })
        .expect("fixture account");
    let workspace = command
        .get_current_dir()
        .expect("isolated workspace")
        .canonicalize()
        .expect("canonical fixture workspace");
    {
        let store = haider_store::Store::open(&command.profile).expect("upgrade profile");
        store.put_provider_models(
            "haider-code",
            r#"[{"slug":"deepseek-v4-flash","display_name":"DeepSeek V4 Flash","supported_efforts":[],"visible":true}]"#,
            None,
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_millis().try_into().expect("epoch milliseconds"),
        ).expect("published post-upgrade catalog");
        let connection = rusqlite::Connection::open(command.profile.join("store.sqlite"))
            .expect("fixture database");
        let sql = include_str!("fixtures/preupgrade-go-session.sql").replace(
            "/private/tmp/h972-preupgrade-8vnw1rvt/workspace",
            &workspace
                .to_string_lossy()
                .replace('\\', "\\\\")
                .replace('\'', "''"),
        );
        connection
            .execute_batch(&sql)
            .expect("import actual release session and journal");
    }
    // Production account resolution, with no ambient credentials or fake
    // provider injection inherited from the host test process.
    command.env_clear();
    for name in ["PATH", "SYSTEMROOT", "WINDIR", "PATHEXT"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let profile = command.profile.clone();
    configure_test_home(&mut command, &profile);
    command
        .env("HAIDER_PROFILE_DIR", &profile)
        .env("HAIDER_DISCOVERY_DISABLED", "1")
        .env("HAIDER_NO_UPDATE_CHECK", "1")
        .env("RUST_MIN_STACK", "8388608");
    let invoke = |args: &[&str], expected: i32| {
        let mut child = Command::new(command.get_program());
        child.env_clear().current_dir(&workspace).args(args);
        for (name, value) in command.get_envs() {
            if let Some(value) = value {
                child.env(name, value);
            }
        }
        let output = bounded_output(&mut child, None);
        assert_eq!(
            output.status.code(),
            Some(expected),
            "{args:?}: stdout: {}; stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    let turn_args = [
        "run",
        "--session",
        SESSION,
        "-p",
        "Reply with OK.",
        "--json",
    ];
    let inventory = invoke(&["provider", "list", "--json"], 0);
    let inventory: serde_json::Value =
        serde_json::from_slice(&inventory.stdout).expect("fixture inventory JSON");
    let code = inventory["providers"]
        .as_array()
        .expect("provider rows")
        .iter()
        .find(|row| row["provider"] == "haider-code")
        .expect("Haider Code row");
    assert_eq!(code["inventory"]["state"], "fetched", "{code}");
    assert_eq!(code["availability"], "available", "{code}");
    let output = invoke(&turn_args, 70);
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).expect("refusal JSON");
    assert_eq!(
        result["model"], "Go",
        "never silently substitute the old selection"
    );
    assert_eq!(
        result["provider_rounds"].as_array().expect("rounds").len(),
        0,
        "{result}"
    );
    assert_eq!(result["error"]["code"], "invalid_argument", "{result}");
    let message = result["error"]["message"]
        .as_str()
        .expect("actionable refusal");
    let advertised = message
        .split('`')
        .find(|part| part.starts_with("haider ") && part.contains("--model "))
        .expect("refusal advertises a CLI model-selection command");
    let reselect = |provider: &str| {
        let selector = format!("{provider}/{MODEL}");
        // Fill only the advertised placeholders. Do not reconstruct, fix up,
        // or add arguments to the command being tested.
        let recovery = advertised
            .replace("<session-id>", SESSION)
            .replace("<provider/model>", &selector)
            .replace("<model-id>", &selector);
        invoke(&recovery.split_whitespace().skip(1).collect::<Vec<_>>(), 0);
        let output = invoke(&["session", SESSION, "config", "--json"], 0);
        let selected: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("persisted configuration JSON");
        assert_eq!(selected["session_id"], SESSION);
        assert_eq!(selected["provider"], provider);
        assert_eq!(selected["model"], MODEL);
        let connection = rusqlite::Connection::open(profile.join("store.sqlite"))
            .expect("read durable session selection");
        let metadata: String = connection
            .query_row(
                "SELECT meta_json FROM sessions WHERE id = ?1",
                [SESSION],
                |row| row.get(0),
            )
            .expect("session metadata");
        let metadata: serde_json::Value = serde_json::from_str(&metadata).expect("metadata JSON");
        assert_eq!(metadata["provider"], provider);
        assert_eq!(metadata["model"], MODEL);
    };

    // The fresh inventory can now admit the real discovered ID. Remove only
    // our synthetic secret before its next turn: no real provider may open.
    reselect("haider-code");
    vault.delete(&alias).expect("remove synthetic fixture key");
    let output = invoke(&turn_args, 65);
    let admitted: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("admitted JSON");
    assert_eq!(admitted["model"], MODEL);
    assert!(
        matches!(
            admitted["error"]["code"].as_str(),
            Some("credential_missing" | "provider_error")
        ),
        "{admitted}"
    );
    assert!(
        admitted["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("credential")),
        "{admitted}"
    );
    assert_eq!(
        admitted["provider_rounds"]
            .as_array()
            .expect("rounds")
            .len(),
        0
    );

    // Complete the flow without real credentials or fake-factory injection:
    // the same advertised command can select a configured compatible server.
    let (origin, captured, _, proxy) = spawn_compatible_proxy(Some(
        br#"{"object":"list","data":[{"id":"deepseek-v4-flash","object":"model"}]}"#,
    ));
    invoke(
        &[
            "provider",
            "add",
            "recovery-proxy",
            "--base-url",
            &origin,
            "--api-family",
            "openai",
            "--no-auth",
        ],
        0,
    );
    assert!(matches!(
        captured.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    reselect("recovery-proxy");
    assert!(matches!(
        captured.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    let output = invoke(&turn_args, 0);
    let completed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("turn JSON");
    assert_eq!(completed["session_id"], SESSION);
    assert_eq!(completed["provider"], "recovery-proxy");
    assert_eq!(completed["model"], MODEL);
    assert_eq!(completed["outcome"], "done");
    assert_eq!(
        completed["provider_rounds"]
            .as_array()
            .expect("rounds")
            .len(),
        1
    );
    let request = captured
        .recv_timeout(Duration::from_secs(10))
        .expect("actual HTTP request");
    assert_eq!(request["model"], MODEL);
    proxy.join().expect("recording proxy exits");
    terminate_daemon_pid_checked(live_daemon_pid(&command.profile))
        .expect("stop owned upgrade daemon");
}

#[test]
fn unsupported_claude_import_reports_reason_without_an_impossible_instruction() {
    for fake_mode in [false, true] {
        let mut command = haider();
        let home = test_home(&command.profile);
        let claude = home.join(".claude/.credentials.json");
        std::fs::create_dir_all(claude.parent().expect("parent")).expect("fixture dir");
        std::fs::write(&claude, r#"{"claudeAiOauth":{"accessToken":"synthetic-access","refreshToken":"synthetic-refresh","expiresAt":4102444800123,"scopes":["user:inference"],"subscriptionType":"max"}}"#).expect("synthetic file");
        command
            .env("HAIDER_DISCOVERY_DISABLED", "0")
            .env("HAIDER_CLAUDE_CREDS_PATH", &claude)
            .env("HAIDER_TEST_CLAUDE_CREDENTIAL_STORE", "unavailable")
            .env("HAIDER_CODEX_AUTH_PATH", home.join("no-codex.json"))
            .env_remove("HAIDER_TEST_FAKE_OAUTH_ORIGIN")
            .args(["account", "import", "claude-code"]);
        if fake_mode {
            command.env("HAIDER_TEST_FAKE_OAUTH_ORIGIN", "http://127.0.0.1:9");
        }
        let output = command.output().expect("real CLI");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.status.success(), "unsupported import must refuse");
        assert!(
            text.contains("remain owned by the official client"),
            "{text}"
        );
        assert!(
            !text.contains("--confirm"),
            "unsupported import must not advertise confirmation: {text}"
        );
    }
}

#[cfg(unix)]
#[path = "catalog/partial_writes.rs"]
mod catalog_partial_write;
