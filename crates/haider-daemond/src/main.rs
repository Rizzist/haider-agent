//! Thin `haiderd` entry point; lifecycle ownership lives in `haider-daemon`.
//!
//! Exit codes: 0 graceful drain, 130 forced termination (128 + SIGINT
//! convention), otherwise `DaemonError::exit_code` (sysexits; 75 = a daemon
//! for this profile is already running).

#![cfg_attr(not(test), forbid(clippy::disallowed_methods))]
use haider_daemon::{
    BUILD_UUID, BUILD_VERSION, DaemonConfig, DaemonDependencies, ProviderFactory,
    ProviderFactoryConfig, ResolvedTurnProvider, ShutdownOutcome, process_started_unix_ms,
    run_with_signals_and_dependencies_and_readiness_and_liveness,
};
use haider_protocol::error::HaiderError;
use haider_protocol::session::SessionMetadataV1;
use haider_provider::FakeProvider;
use std::collections::HashMap;
use std::path::PathBuf;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

mod client_self_test;
mod telemetry;

/// TEST-ONLY seam, OFF by default (W3c3 M3).
///
/// When set to a `FakeProvider` step script (the same JSON the CLI's
/// `HAIDER_FAKE_SCRIPT_JSON` takes), or to `{ "by_model": { model: steps } }`,
/// the daemon resolves each turn to the specified deterministic provider
/// instead of the account store. The model map lets one private replay give
/// independent parent and child scripts without relying on scheduling.
/// The seam exists because `scripts/tui-probes/pty-probe-live.py` drives the REAL `haider`
/// binary against the REAL daemon over a real socket, and §6.4 requires
/// that path to pass "deterministically with `FakeProvider` and no network".
///
/// It is never read unless the variable is present, and it can only ever
/// SUBSTITUTE a provider implementation: it grants no capability, relaxes
/// no auth, and touches no credential path. `resolve_for_turn` echoes the
/// SESSION's own provider name, so the worker's factory check still fires.
///
/// It does NOT narrow `session.create`'s whitelist to `{"fake"}`: every
/// turn resolves to the fake regardless of what the session was created
/// with, so the release default is accepted too (otherwise a client using
/// its own profile's provider is rejected for a provider the daemon was
/// never going to call). The containment that DOES hold is announcement,
/// not restriction — see below.
///
/// Because an auto-spawned daemon inherits the launcher's environment, a
/// variable left exported in a shell, a `.envrc` or a CI runner would
/// otherwise produce a lingering singleton answering every later turn from
/// a fake, with nothing on screen to say so. Two guards close that: the
/// daemon refuses to start unless the value parses as a script (a typo
/// exits 64 rather than degrading), and it announces itself loudly on
/// stderr AND in its log so the profile's daemon.log names the condition.
const FAKE_PROVIDER_ENV: &str = "HAIDER_TEST_FAKE_PROVIDER";
/// TEST-ONLY companion of [`FAKE_PROVIDER_ENV`], read only while that seam
/// is armed: a JSON object `{"<model>": <context window>}` giving the fake
/// turns per-model windows, so a real-binary PTY probe can exercise the
/// context meter and compaction thresholds per model (973-context-meter).
/// Models it does not name keep the honest unknown window.
const FAKE_CONTEXT_WINDOWS_ENV: &str = "HAIDER_TEST_FAKE_CONTEXT_WINDOWS";
const READY_DELAY_ENV: &str = "HAIDER_TEST_READY_DELAY_MS";
const DISABLE_ENDPOINT_RECOVERY_ENV: &str = "HAIDER_TEST_DISABLE_ENDPOINT_LOSS_RECOVERY";
const DISABLE_DEGRADED_IDLE_REAP_ENV: &str = "HAIDER_TEST_DISABLE_DEGRADED_IDLE_REAP";
const MAX_TEST_READY_DELAY_MS: u64 = 10_000;
const EX_SOFTWARE: u8 = 70;
// This mitigation makes Tokio workers match the deliberately large daemon
// entry stack and raises the depth at which accidental recursion overflows.
// It does not make recursion safe or close this failure class: recursive work
// must still be bounded or rewritten iteratively, and every worker reserves
// this much virtual address space while its committed pages grow on demand.
const DAEMON_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;
/// Four workers retain parallel I/O progress while avoiding one runtime worker
/// per detected host CPU. Keep the explicit deep stack: actor futures still
/// exercise the multi-megabyte stack mutation pin below.
const DAEMON_WORKER_THREADS: usize = 4;

#[cfg(not(windows))]
fn main() -> ExitCode {
    let _phase_trace = haider_platform::phase_trace::ExitGuard;
    initialize_process_diagnostics();
    let Some(parsed) = (match prepare_dispatch() {
        Ok(parsed) => parsed,
        Err(code) => return code,
    }) else {
        return ExitCode::SUCCESS;
    };
    match daemon_runtime() {
        Ok(runtime) => runtime.block_on(dispatch(parsed)),
        Err(error) => {
            eprintln!("haiderd: could not start async runtime: {error}");
            ExitCode::from(EX_SOFTWARE)
        }
    }
}

// `run_with_signals_and_dependencies` owns the whole daemon lifecycle and
// produces a large debug future. Poll it on an explicitly sized Windows
// entry thread; Unix constructs the same explicitly sized Tokio runtime on
// its ordinary process main thread.
#[cfg(windows)]
fn main() -> ExitCode {
    let _phase_trace = haider_platform::phase_trace::ExitGuard;
    initialize_process_diagnostics();
    let Some(parsed) = (match prepare_dispatch() {
        Ok(parsed) => parsed,
        Err(code) => return code,
    }) else {
        return ExitCode::SUCCESS;
    };
    let launched = std::thread::Builder::new()
        .name("haiderd-main".into())
        .stack_size(DAEMON_THREAD_STACK_BYTES)
        .spawn(move || daemon_runtime().map(|runtime| runtime.block_on(dispatch(parsed))));
    match launched {
        Ok(thread) => match thread.join() {
            Ok(Ok(code)) => code,
            Ok(Err(error)) => {
                eprintln!("haiderd: could not start async runtime: {error}");
                ExitCode::from(EX_SOFTWARE)
            }
            Err(_) => {
                eprintln!("haiderd: main runtime thread panicked");
                ExitCode::from(EX_SOFTWARE)
            }
        },
        Err(error) => {
            eprintln!("haiderd: could not start main runtime thread: {error}");
            ExitCode::from(EX_SOFTWARE)
        }
    }
}

fn daemon_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    let _phase =
        haider_platform::phase_trace::scope(haider_platform::phase_trace::Phase::RuntimeInit);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(DAEMON_WORKER_THREADS)
        .enable_all()
        .thread_name("haiderd-worker")
        .thread_stack_size(DAEMON_THREAD_STACK_BYTES)
        .build()
}

fn initialize_process_diagnostics() {
    telemetry::install_opt_in();
    let started = process_started_unix_ms();
    std::panic::set_hook(Box::new(move |panic| {
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("unnamed");
        let (line, column) = panic
            .location()
            .map_or((0, 0), |location| (location.line(), location.column()));
        // This is explicitly an ordinary Rust-panic marker. The payload is
        // intentionally omitted because it can contain prompts, arguments,
        // paths, tokens, or other user data. Direct runtime termination does
        // not run this hook; the pre-dispatch journal covers that class.
        eprintln!(
            "haiderd: diagnostic event=rust_panic_hook build={BUILD_VERSION} \
             build_uuid={BUILD_UUID} pid={} process_started_unix_ms={started} \
             thread={} source_line={line} source_column={column}",
            std::process::id(),
            safe_thread_name(thread),
        );
    }));
}

fn prepare_dispatch() -> Result<Option<ParsedArgs>, ExitCode> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if matches!(args.as_slice(), [argument] if argument == "--version") {
        println!("haiderd {}", env!("CARGO_PKG_VERSION"));
        return Ok(None);
    }
    // The daemon re-executes itself as its computer-use presence overlay (a
    // UI process that needs the real main thread); it never starts a daemon.
    if matches!(args.as_slice(), [argument] if argument == haider_tools::presence::PRESENCE_HELPER_ARG)
    {
        let status = haider_tools::presence::run_presence_overlay_helper();
        return Err(ExitCode::from(u8::try_from(status).unwrap_or(EX_SOFTWARE)));
    }
    if matches!(args.as_slice(), [argument] if argument == "--client-self-test")
        || matches!(args.as_slice(), [argument, flag, _] if argument == "--client-self-test" && flag == "--payload")
    {
        let payload = args.get(2).map(std::path::PathBuf::from);
        let launched = std::thread::Builder::new()
            .name("haider-self-test".into())
            .stack_size(DAEMON_THREAD_STACK_BYTES)
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(client_self_test::self_test(payload)),
                    Err(error) => {
                        eprintln!("haider self-test: runtime failed: {error}");
                        ExitCode::from(EX_SOFTWARE)
                    }
                }
            });
        return match launched {
            Ok(thread) => Err(thread.join().unwrap_or(ExitCode::from(EX_SOFTWARE))),
            Err(error) => {
                eprintln!("haider self-test: thread failed: {error}");
                Err(ExitCode::from(EX_SOFTWARE))
            }
        };
    }
    let parsed = match parse_args(args.into_iter()) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("haiderd: {message}");
            return Err(ExitCode::from(64));
        }
    };
    if let Err(message) = configure_runtime_temp(&parsed.config.runtime_dir) {
        eprintln!("haiderd: {message}");
        return Err(ExitCode::from(70));
    }
    Ok(Some(parsed))
}

#[allow(unsafe_code)]
fn configure_runtime_temp(runtime_dir: &std::path::Path) -> Result<(), String> {
    let temp = haider_platform::daemon_temp_directory_path(runtime_dir)
        .map_err(|error| format!("cannot choose private daemon temp path: {error}"))?;
    // SAFETY: process entry calls this before constructing Tokio or spawning
    // the Windows entry thread, so no other thread can read the environment
    // while these process-wide variables are updated.
    unsafe {
        #[cfg(unix)]
        std::env::set_var("TMPDIR", &temp);
        #[cfg(windows)]
        {
            std::env::set_var("TEMP", &temp);
            std::env::set_var("TMP", &temp);
        }
    }
    Ok(())
}

async fn dispatch(parsed: ParsedArgs) -> ExitCode {
    let dependencies = match test_dependencies() {
        Ok(dependencies) => dependencies,
        Err(message) => {
            eprintln!("haiderd: {message}");
            return ExitCode::from(64);
        }
    };
    match run_with_signals_and_dependencies_and_readiness_and_liveness(
        parsed.config,
        dependencies,
        parsed.readiness,
        parsed.liveness,
        parsed.idle_linger,
    )
    .await
    {
        Ok(ShutdownOutcome::Graceful) => ExitCode::SUCCESS,
        Ok(ShutdownOutcome::Forced) => ExitCode::from(130),
        Err(error) => {
            // Every spawned candidate owns a distinct output file. Suppressing
            // repeated lock-contention errors at the profile level therefore
            // creates convincing-but-empty process logs and hides the only
            // event that process experienced.
            eprintln!("haiderd: {error}");
            ExitCode::from(error.exit_code())
        }
    }
}

fn safe_thread_name(name: &str) -> String {
    if name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    {
        name.to_owned()
    } else {
        "redacted".into()
    }
}

/// Production dependencies, unless the test seam above is armed.
fn test_dependencies() -> Result<DaemonDependencies, String> {
    let Some(script) = std::env::var_os(FAKE_PROVIDER_ENV) else {
        return Ok(DaemonDependencies::default());
    };
    let script = script
        .into_string()
        .map_err(|_| format!("{FAKE_PROVIDER_ENV} is not valid UTF-8"))?;
    let fake = FakeProviderRoutes::from_script(&script)?;
    let context_windows = match std::env::var(FAKE_CONTEXT_WINDOWS_ENV) {
        Ok(json) => serde_json::from_str::<std::collections::BTreeMap<String, u64>>(&json)
            .map_err(|error| {
                format!("{FAKE_CONTEXT_WINDOWS_ENV} is not a model→window map: {error}")
            })?,
        Err(std::env::VarError::NotPresent) => std::collections::BTreeMap::new(),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(format!("{FAKE_CONTEXT_WINDOWS_ENV} is not valid UTF-8"));
        }
    };
    eprintln!("haiderd: TEST MODE — every turn resolves to the injected fake provider");
    // Every turn resolves to the fake regardless of what the session was
    // created with, so the creatable set includes the release default too:
    // otherwise a client using the profile's own provider is rejected at
    // `session.create` for a provider the daemon was never going to call.
    let mut providers = haider_provider::BUILTIN_PROVIDER_NAMES
        .into_iter()
        .map(str::to_owned)
        .collect::<std::collections::BTreeSet<_>>();
    providers.insert("fake".to_owned());
    Ok(DaemonDependencies {
        provider_factory: ProviderFactoryConfig::Injected {
            factory: Arc::new(FakeFactory {
                routes: fake,
                context_windows,
            }),
            providers,
        },
        ..DaemonDependencies::default()
    })
}

/// The injected factory: one deterministic provider for every turn, or one
/// per session model when the script is a `by_model` map.
enum FakeProviderRoutes {
    Single(Arc<FakeProvider>),
    ByModel(HashMap<String, Arc<FakeProvider>>),
}

impl FakeProviderRoutes {
    fn from_script(script: &str) -> Result<Self, String> {
        let parsed: serde_json::Value = serde_json::from_str(script)
            .map_err(|error| format!("{FAKE_PROVIDER_ENV} is not JSON: {error}"))?;
        let Some(models) = parsed.get("by_model") else {
            let provider = FakeProvider::from_json(script)
                .map_err(|error| {
                    format!("{FAKE_PROVIDER_ENV} is not a fake-provider script: {error}")
                })?
                .without_request_recording();
            return Ok(Self::Single(Arc::new(provider)));
        };
        let models = models
            .as_object()
            .ok_or_else(|| format!("{FAKE_PROVIDER_ENV}.by_model must be an object"))?;
        if models.is_empty() {
            return Err(format!("{FAKE_PROVIDER_ENV}.by_model must not be empty"));
        }
        let mut routed = HashMap::new();
        for (model, steps) in models {
            if model.trim().is_empty() {
                return Err(format!(
                    "{FAKE_PROVIDER_ENV}.by_model has an empty model name"
                ));
            }
            let provider = FakeProvider::from_json(&steps.to_string())
                .map_err(|error| {
                    format!("{FAKE_PROVIDER_ENV}.by_model.{model} is invalid: {error}")
                })?
                .without_request_recording();
            routed.insert(model.clone(), Arc::new(provider));
        }
        Ok(Self::ByModel(routed))
    }
}

struct FakeFactory {
    routes: FakeProviderRoutes,
    context_windows: std::collections::BTreeMap<String, u64>,
}

#[async_trait::async_trait]
impl ProviderFactory for FakeFactory {
    async fn resolve_for_turn(
        &self,
        metadata: &SessionMetadataV1,
    ) -> Result<ResolvedTurnProvider, HaiderError> {
        let fake = match &self.routes {
            FakeProviderRoutes::Single(fake) => Arc::clone(fake),
            FakeProviderRoutes::ByModel(models) => {
                models.get(&metadata.model).cloned().ok_or_else(|| {
                    HaiderError::new(
                        haider_protocol::error::ErrorCode::InvalidArgument,
                        format!("test fake script has no route for model {}", metadata.model),
                        false,
                    )
                })?
            }
        };
        Ok(ResolvedTurnProvider {
            model_catalog_key: None,
            provider: fake,
            // Echo the SESSION's own provider: the worker rejects a
            // factory that returns a different provider than the session
            // was created with, and the point of this seam is to substitute
            // the IMPLEMENTATION, not to rewrite the session.
            provider_name: metadata.provider.clone(),
            model: metadata.model.clone(),
            context_window: self.context_windows.get(&metadata.model).copied(),
            account_alias: None,
            account_incarnation: None,
            quota_account: None,
            active_no_auth: false,
            initial_rotation: None,
            rotation_budget_consumed: false,
            attempt_resolver: None,
            compaction_promotion: None,
        })
    }
}

/// `haiderd [--profile <id> --store-dir <path> --runtime-dir <path>]`.
///
/// All three identity flags together, or none: a bare `haiderd` resolves the
/// SAME shared profile `haider` resolves (R8's one-resolver law), while a
/// spawning `haider` passes the exact resolved values explicitly. A partial
/// set is refused — mixing resolved and explicit identity could bind a
/// socket for one profile against another profile's store. Every other knob
/// keeps its `DaemonConfig` default.
struct ParsedArgs {
    config: DaemonConfig,
    readiness: Option<haider_platform::DaemonReadyNotifier>,
    liveness: Option<haider_platform::DaemonLivenessWatcher>,
    idle_linger: Option<Duration>,
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<ParsedArgs, String> {
    let mut profile = None;
    let mut store_dir = None;
    let mut runtime_dir = None;
    let mut readiness = None;
    let mut liveness = None;
    let mut idle_linger_ms = None;
    let mut args = args;
    while let Some(argument) = args.next() {
        let value = args
            .next()
            .ok_or_else(|| format!("missing value for `{argument}`"))?;
        match argument.as_str() {
            "--profile" => profile = Some(value),
            "--store-dir" => store_dir = Some(PathBuf::from(value)),
            "--runtime-dir" => runtime_dir = Some(PathBuf::from(value)),
            haider_platform::DAEMON_READINESS_ARG => readiness = Some(value),
            haider_platform::DAEMON_LIVENESS_ARG => liveness = Some(value),
            haider_platform::DAEMON_IDLE_LINGER_ARG => idle_linger_ms = Some(value),
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    let mut config = match (profile, store_dir, runtime_dir) {
        (Some(profile), Some(store_dir), Some(runtime_dir)) => {
            let env = haider_client::ProfileEnv::capture();
            let store_dir = haider_client::canonicalize_path_allow_missing(store_dir)
                .map_err(|error| format!("cannot canonicalize store directory: {error}"))?;
            let runtime_dir = haider_client::canonicalize_path_allow_missing(runtime_dir)
                .map_err(|error| format!("cannot canonicalize runtime directory: {error}"))?;
            // The identity flags are explicit, but the release-owned default
            // model still resolves through the ONE shared precedence
            // (HAIDER_MODEL, then <store_dir>/config.json, then packaged).
            let default_model = haider_client::resolve_default_model_for(&store_dir, &env)
                .map_err(|error| format!("cannot resolve default model: {error}"))?;
            let mut config = DaemonConfig::new(profile, store_dir, runtime_dir);
            config.default_model = default_model;
            config
                .load_profile_limit_wait_settings()
                .map_err(|error| format!("cannot resolve limit-wait settings: {error}"))?;
            config
        }
        (None, None, None) => {
            let env = haider_client::ProfileEnv::capture();
            let resolved = haider_client::resolve_profile(&env)
                .map_err(|error| format!("cannot resolve profile: {error}"))?;
            let mut config = DaemonConfig::new(
                resolved.profile_id,
                resolved.store_dir,
                resolved.runtime_dir,
            );
            config.default_model = resolved.default_model;
            config
                .load_profile_limit_wait_settings()
                .map_err(|error| format!("cannot resolve limit-wait settings: {error}"))?;
            config
        }
        _ => {
            return Err(
                "--profile, --store-dir, and --runtime-dir must be given together (or all \
                 omitted to resolve the shared default profile)"
                    .into(),
            );
        }
    };
    // `HAIDER_DISCOVERY_DISABLED` (any value but `0`): disable background
    // discovery, both first-party device-store probing and automatic catalog
    // flights after credential mutations. Explicit foreground refreshes stay
    // available. Tests and CI set this so throwaway profiles never contact
    // ambient credential stores or remote catalogs implicitly.
    if std::env::var_os("HAIDER_DISCOVERY_DISABLED").is_some_and(|value| value != "0") {
        config.discovery_disabled = true;
    }
    if let Some(value) = std::env::var_os(READY_DELAY_ENV) {
        if std::env::var_os(FAKE_PROVIDER_ENV).is_none() {
            return Err(format!("{READY_DELAY_ENV} requires {FAKE_PROVIDER_ENV}"));
        }
        let value = value
            .into_string()
            .map_err(|_| format!("{READY_DELAY_ENV} must be valid UTF-8"))?;
        let millis = value
            .parse::<u64>()
            .map_err(|_| format!("{READY_DELAY_ENV} requires a positive integer"))?;
        if millis == 0 || millis > MAX_TEST_READY_DELAY_MS {
            return Err(format!(
                "{READY_DELAY_ENV} must be between 1 and {MAX_TEST_READY_DELAY_MS}"
            ));
        }
        config.inject_before_ready_delay = Some(Duration::from_millis(millis));
    }
    for (name, target) in [
        (
            DISABLE_ENDPOINT_RECOVERY_ENV,
            &mut config.inject_disable_endpoint_loss_recovery,
        ),
        (
            DISABLE_DEGRADED_IDLE_REAP_ENV,
            &mut config.inject_disable_degraded_idle_reap,
        ),
    ] {
        if std::env::var_os(name).is_some_and(|value| value != "0") {
            if std::env::var_os(FAKE_PROVIDER_ENV).is_none() {
                return Err(format!("{name} requires {FAKE_PROVIDER_ENV}"));
            }
            *target = true;
        }
    }
    let readiness = readiness
        .map(|token| haider_platform::DaemonReadyNotifier::from_spawn_token(&token))
        .transpose()
        .map_err(|error| format!("invalid startup readiness coordinate: {error}"))?;
    let liveness = liveness
        .map(|token| haider_platform::DaemonLivenessWatcher::from_spawn_token(&token))
        .transpose()
        .map_err(|error| format!("invalid launcher-liveness coordinate: {error}"))?;
    let idle_linger = idle_linger_ms
        .map(|value| {
            let millis = value
                .parse::<u64>()
                .map_err(|_| "--idle-linger-ms requires a positive integer".to_owned())?;
            if millis == 0 {
                return Err("--idle-linger-ms must be greater than zero".to_owned());
            }
            if millis > 3_600_000 {
                return Err("--idle-linger-ms must not exceed 3600000".to_owned());
            }
            Ok(Duration::from_millis(millis))
        })
        .transpose()?;
    if idle_linger.is_some() && liveness.is_none() {
        return Err("--idle-linger-ms requires --launcher-liveness".to_owned());
    }
    config.idle_ttl = liveness
        .as_ref()
        .map(|_| idle_linger.unwrap_or(Duration::ZERO));
    Ok(ParsedArgs {
        config,
        readiness,
        liveness,
        idle_linger,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const STACK_PROBE_CHILD: &str = "HAIDER_DAEMON_STACK_PROBE_CHILD";
    const STACK_PROBE_BYTES: usize = 3 * 1024 * 1024;

    #[inline(never)]
    fn consume_worker_stack() -> u8 {
        let mut bytes = [0_u8; STACK_PROBE_BYTES];
        for index in (0..bytes.len()).step_by(4096) {
            bytes[index] = u8::try_from((index / 4096) % 251).unwrap_or_default();
        }
        std::hint::black_box(&bytes);
        bytes[STACK_PROBE_BYTES - 4096]
    }

    /// MUTATION PIN (daemon worker stack): remove the `thread_stack_size`
    /// call from `daemon_runtime`. The isolated child then terminates with
    /// `thread 'haiderd-worker' has overflowed its stack`, while this parent
    /// reports a normal assertion failure instead of aborting the test suite.
    #[test]
    fn daemon_runtime_workers_have_explicit_stack_headroom() {
        if std::env::var_os(STACK_PROBE_CHILD).is_some() {
            let runtime = daemon_runtime()
                .unwrap_or_else(|error| panic!("construct daemon runtime: {error}"));
            let touched = runtime.block_on(async {
                tokio::spawn(async { consume_worker_stack() })
                    .await
                    .unwrap_or_else(|error| panic!("join worker stack probe: {error}"))
            });
            assert_ne!(touched, 255, "probe must touch every stack page");
            return;
        }

        let executable = std::env::current_exe()
            .unwrap_or_else(|error| panic!("locate current test executable: {error}"));
        let output = std::process::Command::new(executable)
            .args([
                "--exact",
                "tests::daemon_runtime_workers_have_explicit_stack_headroom",
                "--nocapture",
            ])
            .env(STACK_PROBE_CHILD, "1")
            .env_remove("TOKIO_WORKER_STACK_SIZE")
            .output()
            .unwrap_or_else(|error| panic!("launch isolated stack probe: {error}"));
        assert!(
            output.status.success(),
            "isolated worker stack probe failed with {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// MUTATION CHECK: removing the explicit worker count restores Tokio's
    /// host-parallelism default (ten workers on the measurement host).
    #[test]
    fn daemon_runtime_has_bounded_worker_count() {
        let runtime = daemon_runtime()
            .unwrap_or_else(|error| panic!("construct bounded daemon runtime: {error}"));
        assert_eq!(runtime.metrics().num_workers(), DAEMON_WORKER_THREADS);
    }
}
