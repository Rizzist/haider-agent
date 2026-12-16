#![allow(clippy::expect_used)] // tests may expect; the lint guards src/ only

//! Runtime laws for the U1 `usage.report` service: meter routing, the
//! cache/poll floor, typed unavailability, JWT identity enrichment, and the
//! journal fold's attribution arithmetic.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use haider_accounts::{MemoryVault, SecretHandle, Vault};
use haider_core::UsageLimitMeter;
use haider_protocol::EventPayload;
use haider_protocol::agent::AgentUsageMetrics;
use haider_protocol::credential::{
    AccountIdentity, AuthMethod, CredentialAttentionReason, CredentialDescriptor, CredentialStatus,
};
use haider_protocol::envelope::{EventEnvelope, PromptRender, RawEnvelope, RenderTargets};
use haider_protocol::ids::{
    AgentId, ArtifactRef, CredentialAlias, DeviceId, EventId, RunId, SessionId,
};
use haider_protocol::orchestration::{
    OrchestrationGraphModeV1, OrchestrationRequestAttributionV1, ScriptCountsV1,
    ScriptTerminalStatusV1, ScriptTerminalV1,
};
use haider_protocol::pipe::InstructEvidenceRef;
use haider_protocol::provider::{
    AccountUsage, CacheCostEstimate, CacheStatAvailability, NormalizedUsage, RequestUsage, Usage,
    UsageRequestKind, UsageScope, UsageSource,
};
use haider_protocol::session::ModelSelected;
use haider_protocol::usage::{
    AccountMeterStateV1, HaiderCodeAllowanceStateV1, HaiderCodePlanSnapshotV1,
    HaiderCodeWeeklyAllowanceV1, UsageHistoryModelTotalV1, UsageHistoryRangeDayV1, UsageWindowV1,
};
use haider_provider::{MeterReading, MeterUnavailable};

use super::{
    MeterCacheEntry, MeterTokenSource, OpenAiTokenIdentity, SessionFolder, UsageMeterHttp,
    UsageReportService, attribute_session, credential_meter_unavailable_reason,
    enrich_usage_history_costs, meter_for, openai_token_identity,
};
use crate::haider_code_plan::{PlanFetchOutcome, PlanMeterValues, classify_account_response};

/// The exact anthropic-oauth body captured LIVE on 2026-08-05 (also frozen
/// as `haider-provider/tests/fixtures/usage/anthropic_oauth_usage_live.json`).
const ANTHROPIC_LIVE_BODY: &str = r#"{"five_hour":{"utilization":60.0,"resets_at":"2026-08-05T09:50:00.833669+00:00","limit_dollars":null,"used_dollars":null,"remaining_dollars":null},"seven_day":{"utilization":12.0,"resets_at":"2026-08-05T21:00:00.833689+00:00","limit_dollars":null,"used_dollars":null,"remaining_dollars":null},"seven_day_opus":null,"seven_day_sonnet":null,"extra_usage":{"is_enabled":false},"limits":[]}"#;

fn descriptor(provider: &str, alias: &str, auth_method: AuthMethod) -> CredentialDescriptor {
    CredentialDescriptor {
        credential_digest: None,
        alias: CredentialAlias::new(alias),
        provider: provider.into(),
        base_url: None,
        auth_method,
        identity: format!("{alias}@example.invalid"),
        status: CredentialStatus::Ok,
        active: true,
        label: None,
        account_identity: None,
        incarnation: 1,
        created_at_ms: None,
    }
}

fn openai_descriptor(alias: &str, account_id: &str) -> CredentialDescriptor {
    let mut descriptor = descriptor("openai-oauth", alias, AuthMethod::OAuth);
    descriptor.account_identity = Some(AccountIdentity {
        subject_hash: Some(format!("synthetic-subject-{alias}")),
        email: Some(format!("{alias}@example.invalid")),
        display_name: None,
        account_id: Some(account_id.to_owned()),
        plan: Some("pro".into()),
        issuer: Some("https://auth.openai.com".into()),
        captured_at: 1,
        verified: false,
    });
    descriptor
}

fn snapshot(descriptors: Vec<CredentialDescriptor>) -> crate::accounts::AccountsSnapshot {
    Arc::new(std::sync::Mutex::new(descriptors))
}

async fn pending_intake_meter_cache(provider: &str, alias_field: &str, legacy: bool) {
    let account = descriptor(provider, "reused-meter-alias", AuthMethod::OAuth);
    let alias = account.alias.clone();
    let (_root, store) = empty_store().await;
    if !legacy {
        store
            .account_add_claim_receipt("original".into(), "original".into(), "{}".into())
            .await
            .expect("claim original");
        store
            .finalize_account_add_receipt(
                "original".into(),
                haider_store::AccountAddReceiptResponse {
                    descriptor: account.clone(),
                },
            )
            .await
            .expect("original");
    }
    let now = 1_777_075_200_000;
    let http = Arc::new(StubHttp::new([]));
    let service = service_with_clock(
        vec![account.clone()],
        None,
        http.clone(),
        Arc::new(AtomicU64::new(now)),
    )
    .with_account_store(store.clone());
    let identity = service
        .current_identity(provider, &alias)
        .await
        .expect("original identity");
    let key = (provider.to_owned(), alias.clone());
    service
        .cache_accounts
        .lock()
        .expect("cache identity")
        .insert(key.clone(), identity.clone());
    service.cache.lock().await.insert(
        key,
        MeterCacheEntry {
            fetched_at_ms: now,
            outcome: Ok(MeterReading {
                windows: vec![UsageWindowV1 {
                    window: "weekly".into(),
                    utilization: 1.0,
                    resets_at_ms: Some(now + 60_000),
                    label: None,
                }],
                basis_points: vec![10_000],
                plan: None,
                reset_credits: None,
                previous_resets: vec![],
            }),
            fresh: false,
            token_identity: OpenAiTokenIdentity::default(),
        },
    );
    assert!(
        service
            .cached_limit(provider, &alias, "weekly", "fake-model")
            .await
            .is_some()
    );
    // An unrelated pending command must preserve the existing cache.
    store
        .account_add_claim_receipt(
            "other".into(),
            "other".into(),
            serde_json::json!({alias_field: "other-alias"}).to_string(),
        )
        .await
        .expect("other claim");
    assert!(
        service
            .cached_limit(provider, &alias, "weekly", "fake-model")
            .await
            .is_some()
    );
    store
        .account_add_claim_receipt(
            "replacement".into(),
            "replacement".into(),
            serde_json::json!({alias_field: alias}).to_string(),
        )
        .await
        .expect("replacement claim");
    // The published A descriptor/revision deliberately remain unchanged, just
    // as after external B persistence followed by a failed final receipt.
    assert!(!service.account_is_current(&identity).await);
    assert!(
        service
            .cached_limit(provider, &alias, "weekly", "fake-model")
            .await
            .is_none()
    );
    assert!(service.cached_meter(&identity).await.is_none());
    let mut replacement = account;
    replacement.identity = "account B".into();
    // Production finalizers publish execution B while the receipt is pending,
    // before a completed receipt can make B's quota identity usable.
    service.snapshot.lock().expect("publish B")[0] = replacement.clone();
    assert!(service.current_identity(provider, &alias).await.is_none());
    store
        .finalize_account_add_receipt(
            "replacement".into(),
            haider_store::AccountAddReceiptResponse {
                descriptor: replacement,
            },
        )
        .await
        .expect("repair receipt");
    assert!(service.current_identity(provider, &alias).await.is_some());
    assert!(
        service
            .cached_limit(provider, &alias, "weekly", "fake-model")
            .await
            .is_none()
    );
    // Legitimate identity hydration/refresh after intake must remain usable.
    service.snapshot.lock().expect("hydrate B")[0].identity = "hydrated B".into();
    assert!(service.current_identity(provider, &alias).await.is_some());
    let successor = service
        .current_identity(provider, &alias)
        .await
        .expect("resolved B");
    let key = (provider.to_owned(), alias.clone());
    service
        .cache_accounts
        .lock()
        .expect("B cache identity")
        .insert(key.clone(), successor.clone());
    service.cache.lock().await.insert(
        key,
        MeterCacheEntry {
            fetched_at_ms: now,
            outcome: Ok(MeterReading {
                windows: vec![UsageWindowV1 {
                    window: "weekly".into(),
                    utilization: 1.0,
                    resets_at_ms: Some(now + 120_000),
                    label: None,
                }],
                basis_points: vec![10_000],
                plan: None,
                reset_credits: None,
                previous_resets: vec![],
            }),
            fresh: false,
            token_identity: OpenAiTokenIdentity::default(),
        },
    );
    assert!(
        service
            .cached_limit_for_request(provider, &alias, "weekly", "fake-model", Some(&identity))
            .await
            .is_none(),
        "A's resolved request cannot adopt B's freshly cached reset"
    );
    assert!(
        service
            .cached_limit_for_request(provider, &alias, "weekly", "fake-model", None)
            .await
            .is_none(),
        "missing request provenance never uses a display descriptor fallback"
    );
    assert_eq!(
        service
            .cached_limit_for_request(provider, &alias, "weekly", "fake-model", Some(&successor))
            .await
            .expect("B's own reset")
            .resets_at_ms,
        Some(now + 120_000)
    );
    assert_eq!(http.calls(), 0, "quota fallback never probes a provider");
}

#[tokio::test]
async fn intake_meter_codex_cache_isolates_all_intake_doors() {
    for field in ["physical_alias", "alias"] {
        for legacy in [false, true] {
            pending_intake_meter_cache("openai-oauth", field, legacy).await;
        }
    }
}

#[tokio::test]
async fn intake_meter_anthropic_cache_isolates_all_intake_doors() {
    for field in ["physical_alias", "alias"] {
        for legacy in [false, true] {
            pending_intake_meter_cache("anthropic-oauth", field, legacy).await;
        }
    }
}

#[tokio::test]
async fn intake_meter_kimi_cache_isolates_all_intake_doors() {
    for field in ["physical_alias", "alias"] {
        for legacy in [false, true] {
            pending_intake_meter_cache("kimi-oauth", field, legacy).await;
        }
    }
}

#[tokio::test]
async fn intake_meter_grok_cache_isolates_all_intake_doors() {
    for field in ["physical_alias", "alias"] {
        for legacy in [false, true] {
            pending_intake_meter_cache("grok-oauth", field, legacy).await;
        }
    }
}

#[tokio::test]
async fn intake_meter_inflight_request_cannot_use_successor_credit() {
    use haider_core::{HarnessActor, HarnessConfig, MemoryStore, SubmitTurn};
    use haider_protocol::state::RunState;
    use haider_provider::{
        FakeProvider, FakeStep, Provider, ProviderError, ProviderStream, TurnRequest,
    };
    struct GatedProvider {
        inner: FakeProvider,
        first: std::sync::atomic::AtomicBool,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    #[async_trait::async_trait]
    impl Provider for GatedProvider {
        async fn capabilities(&self) -> haider_protocol::provider::CapabilityDoc {
            self.inner.capabilities().await
        }
        async fn stream_turn(&self, request: TurnRequest) -> Result<ProviderStream, ProviderError> {
            if self.first.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.inner.stream_turn(request).await
        }
    }
    let (_root, store) = empty_store().await;
    let account = descriptor("haider-code", "identical-request-alias", AuthMethod::ApiKey);
    let alias = account.alias.clone();
    let claim = |command: &'static str| {
        let store = store.clone();
        let account = account.clone();
        async move {
            store
                .login_claim_receipt(
                    command.into(),
                    command.into(),
                    serde_json::json!({"physical_alias": account.alias}).to_string(),
                )
                .await
                .expect("claim");
            store
                .finalize_login_receipt(
                    command.into(),
                    haider_store::LoginReceiptResponse {
                        descriptor: account,
                    },
                )
                .await
                .expect("commit")
        }
    };
    claim("A").await;
    let now = 1_777_075_200_000;
    let service = Arc::new(
        service_with_clock(
            vec![account.clone()],
            None,
            Arc::new(StubHttp::new([])),
            Arc::new(AtomicU64::new(now)),
        )
        .with_account_store(store.clone()),
    );
    let original = service
        .current_identity("haider-code", &alias)
        .await
        .expect("resolved A");
    for successor_control in [false, true] {
        let provider = Arc::new(GatedProvider {
            inner: FakeProvider::new(vec![
                FakeStep::ReplayHttpError {
                    family: "openai".into(),
                    status: 429,
                    body: r#"{"error":{"type":"usage_limit_reached"}}"#.into(),
                },
                FakeStep::EmitText {
                    text: "done".into(),
                },
                FakeStep::Finish {
                    reason: haider_protocol::provider::FinishReason::EndTurn,
                },
            ]),
            first: std::sync::atomic::AtomicBool::new(!successor_control),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let mut config = HarnessConfig::for_session(
            SessionId::new(if successor_control {
                "scoped-B"
            } else {
                "scoped-A"
            }),
            DeviceId::new("synthetic"),
            1,
            1,
        );
        config.usage_scope.provider = "haider-code".into();
        config.usage_scope.auth_scope = "api_key".into();
        config.usage_account = Some(alias.clone());
        config.quota_account = if successor_control {
            service.current_identity("haider-code", &alias).await
        } else {
            Some(original.clone())
        };
        config.usage_limit_meter = Some(service.clone());
        let actor = HarnessActor::spawn(config, provider.clone(), Arc::new(MemoryStore::new()));
        let mut events = actor.subscribe();
        let turn = actor
            .submit_turn(SubmitTurn::new("own-account quota decision"))
            .await
            .expect("turn");
        if !successor_control {
            provider.entered.notified().await;
            claim("B").await; // Same descriptor values; receipt revision identifies the new intake.
            let mut plan = match classify_account_response(200, br#"{"plan":"go","weekly_allowance":{"percent_remaining":0},"usage_credits_usd":7,"auto_topup_enabled":false}"#) { PlanFetchOutcome::Snapshot(reading) => reading.snapshot, other => panic!("B plan: {other:?}") };
            plan.weekly_allowance.as_mut().expect("weekly").resets_at_ms = Some(now + 900_000);
            service
                .capture_haider_code_plan_status(
                    &store,
                    alias.clone(),
                    plan,
                    PlanMeterValues::default(),
                )
                .await
                .expect("B credit");
            assert!(
                service.overage_funded("haider-code", &alias).await,
                "B is funded, but A did not resolve B"
            );
            assert!(
                !service
                    .overage_funded_for_request("haider-code", &alias, None)
                    .await,
                "no request identity may fall back to the current descriptor"
            );
            provider.release.notify_one();
        }
        let decision = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match events
                    .recv()
                    .await
                    .expect("event")
                    .payload
                    .decode_event()
                    .expect("typed")
                {
                    EventPayload::RunParked(_) => break "parked",
                    EventPayload::RunState(RunState::Retrying { .. }) => break "retrying",
                    EventPayload::RunState(RunState::Done) => break "done",
                    _ => {}
                }
            }
        })
        .await
        .expect("meter decision");
        assert_eq!(
            decision,
            if successor_control {
                "retrying"
            } else {
                "parked"
            },
            "A cannot inherit B's credit; a request resolved as B keeps its funded behavior"
        );
        turn.cancel();
        tokio::time::timeout(Duration::from_secs(5), turn.wait())
            .await
            .expect("settle")
            .expect("outcome");
    }
    store.close().await.expect("close");
}

#[test]
fn intake_meter_completed_read_cannot_pair_api_key_epochs() {
    use std::future::Future;
    use std::sync::{Condvar, Mutex};
    use std::task::{Context, Waker};

    struct Release(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for Release {
        fn drop(&mut self) {
            *self.0.0.lock().expect("release gate") = true;
            self.0.1.notify_one();
        }
    }
    tokio::runtime::Builder::new_current_thread().max_blocking_threads(1).enable_all().build().expect("runtime").block_on(async {
        let (_root, store) = empty_store().await;
        let mut account = descriptor("haider-code", "fixed-api-display", AuthMethod::ApiKey);
        account.account_identity = Some(AccountIdentity {
            subject_hash: None,
            email: None, display_name: None, account_id: None, plan: None, issuer: None,
            captured_at: 1, verified: false,
        });
        let alias = account.alias.clone();
        let request = serde_json::json!({"physical_alias": alias}).to_string();
        store.login_claim_receipt("A".into(), "A".into(), request.clone()).await.expect("claim A");
        store.finalize_login_receipt("A".into(), haider_store::LoginReceiptResponse { descriptor: account.clone() }).await.expect("commit A");
        let now = 1_777_075_200_000;
        let http = Arc::new(StubHttp::new([]));
        let service = service_with_clock(vec![account.clone()], None, http.clone(), Arc::new(AtomicU64::new(now))).with_account_store(store.clone());
        let original = service.current_identity("haider-code", &alias).await.expect("A identity");
        // Finish the real blocking read without polling its caller, then replace
        // the key using the same display identity and preserved creation time.
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Release(gate.clone());
        let (entered, occupying) = tokio::sync::oneshot::channel();
        let worker = tokio::task::spawn_blocking(move || {
            entered.send(()).expect("worker entered");
            let mut ready = gate.0.lock().expect("gate");
            while !*ready { ready = gate.1.wait(ready).expect("wait"); }
        });
        occupying.await.expect("occupied");
        let mut lookup = Box::pin(service.current_identity("haider-code", &alias));
        let mut context = Context::from_waker(Waker::noop());
        assert!(lookup.as_mut().poll(&mut context).is_pending());
        let sentinel = tokio::task::spawn_blocking(|| ());
        drop(release);
        sentinel.await.expect("read completed");worker.await.expect("worker released");
        let mut replacement = account.clone();
        replacement.account_identity.as_mut().expect("B identity").captured_at = 2;
        store.login_claim_receipt("B".into(), "B".into(), request).await.expect("claim B");
        service.snapshot.lock().expect("publish execution B")[0] = replacement.clone();
        store.finalize_login_receipt("B".into(), haider_store::LoginReceiptResponse { descriptor: replacement.clone() }).await.expect("commit B");
        assert!(lookup.await.is_none(), "A's completed descriptor read cannot adopt B's receipt revision");
        let latest = service.current_identity("haider-code", &alias).await.expect("B identity");
        assert!(!latest.matches_descriptor(&account), "a previously resolved key is a different intake");
        let mut cosmetic = replacement.clone();
        cosmetic.label = Some("cosmetic".into());
        cosmetic.account_identity.as_mut().expect("identity").display_name = Some("repainted".into());
        assert!(latest.matches_descriptor(&cosmetic), "same-key cosmetic changes retain the intake");
        let mut oauth = account.clone();oauth.auth_method = AuthMethod::OAuth;
        let mut refreshed_oauth = oauth.clone();refreshed_oauth.account_identity.as_mut().expect("identity").captured_at = 2;
        assert!(super::same_meter_account(&oauth, &refreshed_oauth), "OAuth claim freshness is not an intake epoch");
        let mut plan = match classify_account_response(200, br#"{"plan":"go","weekly_allowance":{"percent_remaining":0},"usage_credits_usd":7,"auto_topup_enabled":false}"#) {
            PlanFetchOutcome::Snapshot(reading) => reading.snapshot,
            other => panic!("synthetic B plan: {other:?}"),
        };
        plan.weekly_allowance.as_mut().expect("weekly").resets_at_ms = Some(now + 900_000);
        service.capture_haider_code_plan_status(&store, alias.clone(), plan.clone(), PlanMeterValues::default()).await.expect("B plan");
        assert!(service.overage_funded("haider-code", &alias).await, "fresh B credits remain usable");
        plan.usage_credits_usd = Some(0.0);
        service.capture_haider_code_plan_status(&store, alias.clone(), plan.clone(), PlanMeterValues::default()).await.expect("B reset");
        assert_eq!(service.cached_limit("haider-code", &alias, "weekly", "fake-model").await.expect("fresh B reset").resets_at_ms, Some(now + 900_000));
        plan.usage_credits_usd = Some(50.0);
        service.capture_haider_code_plan_for_account(&store, alias.clone(), plan, PlanMeterValues::default(), original).await.expect("late A reply dropped");
        assert!(!service.overage_funded("haider-code", &alias).await, "late A cannot replace B's unfunded plan");
        assert_eq!(http.calls(), 0);
        store.close().await.expect("close");
    });
}

/// Mints a real `SecretHandle` through the vault seam (the only mint).
fn secret(bytes: &[u8]) -> SecretHandle {
    let vault = MemoryVault::default();
    let alias = CredentialAlias::new("mint");
    vault.put(&alias, bytes).expect("put");
    vault.resolve(&alias).expect("resolve")
}

struct StubTokens {
    bytes: Vec<u8>,
}

#[async_trait::async_trait]
impl MeterTokenSource for StubTokens {
    async fn bearer(
        &self,
        _descriptor: &CredentialDescriptor,
    ) -> Result<SecretHandle, MeterUnavailable> {
        Ok(secret(&self.bytes))
    }
}

struct FailingTokens;

#[tokio::test]
async fn meter_bearer_refuses_non_live_issued_bundle() {
    let (broker, descriptor) =
        crate::oauth::non_live_issued_broker_for_sendpoint("anthropic-oauth").await;
    let error = MeterTokenSource::bearer(&broker, &descriptor)
        .await
        .expect_err("remote meter bearer refused");
    assert_eq!(error.reason, "credential_unavailable");
}

#[async_trait::async_trait]
impl MeterTokenSource for FailingTokens {
    async fn bearer(
        &self,
        _descriptor: &CredentialDescriptor,
    ) -> Result<SecretHandle, MeterUnavailable> {
        Err(MeterUnavailable::new("credential_unavailable"))
    }
}

#[test]
fn expired_revoked_and_linked_source_failures_have_distinct_meter_reasons() {
    assert_eq!(
        credential_meter_unavailable_reason(&CredentialStatus::Expired),
        Some("credential_expired")
    );
    assert_eq!(
        credential_meter_unavailable_reason(&CredentialStatus::Revoked),
        Some("credential_revoked")
    );
    for (reason, expected) in [
        (
            CredentialAttentionReason::SourceGone,
            "credential_source_gone",
        ),
        (
            CredentialAttentionReason::SourceUnreadable,
            "credential_source_unreadable",
        ),
        (
            CredentialAttentionReason::OriginClientRequired,
            "credential_origin_client_required",
        ),
        (
            CredentialAttentionReason::PolicyBlocked,
            "credential_policy_blocked",
        ),
    ] {
        assert_eq!(
            credential_meter_unavailable_reason(&CredentialStatus::NeedsAttention { reason }),
            Some(expected)
        );
    }
}

/// Counts calls and serves a fixed (status, body) per URL.
type CapturedMeterRequest = (String, Vec<(&'static str, &'static str)>, Option<String>);

struct StubHttp {
    calls: AtomicU64,
    responses: HashMap<String, (u16, Vec<u8>)>,
    requests: std::sync::Mutex<Vec<CapturedMeterRequest>>,
    retry_after: Option<String>,
}

impl StubHttp {
    fn new(responses: impl IntoIterator<Item = (String, (u16, Vec<u8>))>) -> Self {
        Self {
            calls: AtomicU64::new(0),
            responses: responses.into_iter().collect(),
            requests: std::sync::Mutex::new(Vec::new()),
            retry_after: None,
        }
    }

    fn with_retry_after(mut self, value: &str) -> Self {
        self.retry_after = Some(value.to_owned());
        self
    }

    fn calls(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<CapturedMeterRequest> {
        self.requests.lock().expect("request capture").clone()
    }
}

#[async_trait::async_trait]
impl UsageMeterHttp for StubHttp {
    async fn get(
        &self,
        url: &str,
        _bearer: &SecretHandle,
        extra_headers: &[(&'static str, &'static str)],
        chatgpt_account_id: Option<&str>,
    ) -> Result<super::UsageMeterHttpResponse, MeterUnavailable> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().expect("request capture").push((
            url.to_owned(),
            extra_headers.to_vec(),
            chatgpt_account_id.map(str::to_owned),
        ));
        self.responses
            .get(url)
            .cloned()
            .map(|(status, body)| super::UsageMeterHttpResponse {
                status,
                body,
                retry_after: self.retry_after.clone(),
            })
            .ok_or_else(|| MeterUnavailable::new("transport_error"))
    }
}

fn service_with_clock(
    descriptors: Vec<CredentialDescriptor>,
    tokens: Option<Arc<dyn MeterTokenSource>>,
    http: Arc<dyn UsageMeterHttp>,
    clock: Arc<AtomicU64>,
) -> UsageReportService {
    UsageReportService::with_clock(
        snapshot(descriptors),
        tokens,
        http,
        Box::new(move || clock.load(Ordering::SeqCst)),
    )
}

async fn empty_store() -> (tempfile::TempDir, haider_core::SqliteStoreHandle) {
    let root = tempfile::tempdir().expect("profile dir");
    let store = haider_core::SqliteStoreHandle::open(root.path())
        .await
        .expect("store");
    (root, store)
}

/// LAW (api_key_and_custom_accounts_are_local_only_and_never_probe_http):
/// API-key and custom-provider accounts have NO server meter — the report
/// answers `local_only` for each and the HTTP seam is never touched; an
/// OAuth account with no token source is typed `unavailable`, never a crash
/// and never a fabricated meter.
#[tokio::test]
async fn api_key_and_custom_accounts_are_local_only_and_never_probe_http() {
    let http = Arc::new(StubHttp::new([]));
    let service = service_with_clock(
        vec![
            descriptor("openai", "billing-key", AuthMethod::ApiKey),
            descriptor("opencode-zen", "zen-key", AuthMethod::ApiKey),
            descriptor("gemini", "gem-key", AuthMethod::ApiKey),
            descriptor("anthropic-oauth", "max-sub", AuthMethod::OAuth),
        ],
        None,
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        Arc::new(AtomicU64::new(1_000_000)),
    );
    let (_root, store) = empty_store().await;
    let report = service.report(&store).await.expect("report");
    assert_eq!(report.generated_at_ms, 1_000_000);
    assert_eq!(report.accounts.len(), 4);
    for entry in &report.accounts[..3] {
        assert_eq!(entry.meter, AccountMeterStateV1::LocalOnly, "{entry:?}");
        assert_eq!(entry.auth_method, AuthMethod::ApiKey);
    }
    assert_eq!(
        report.accounts[3].meter,
        AccountMeterStateV1::Unavailable {
            reason: "credential_broker_unavailable".into(),
            retry_at_ms: None,
        }
    );
    assert_eq!(http.calls(), 0, "no meter endpoint may be probed");
}

#[tokio::test]
async fn exhausted_haider_code_weekly_snapshot_supplies_reset_without_network_or_credit_use() {
    let now_ms = 1_777_075_200_000;
    let http = Arc::new(StubHttp::new([]));
    let service = service_with_clock(
        vec![descriptor("haider-code", "haider-main", AuthMethod::ApiKey)],
        None,
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        Arc::new(AtomicU64::new(now_ms)),
    );
    let alias = CredentialAlias::new("haider-main");
    assert!(
        service
            .cached_limit("haider-code", &alias, "weekly", "fake-model")
            .await
            .is_none()
    );
    let (_root, store) = empty_store().await;
    service
        .capture_haider_code_plan_status(
            &store,
            alias.clone(),
            HaiderCodePlanSnapshotV1 {
                plan: Some("go".into()),
                plan_label: None,
                weekly_allowance: Some(HaiderCodeWeeklyAllowanceV1 {
                    percent_remaining: Some(0.0),
                    state: None,
                    resets_at_ms: Some(now_ms + 300_000),
                    grace_until_ms: None,
                }),
                usage_credits_usd: Some(0.0),
                auto_topup_enabled: Some(false),
                hold: None,
                models_live: None,
                refresh_after_s: None,
                cached: Some(false),
            },
            PlanMeterValues {
                weekly_percent_remaining: Some(0),
                credits: None,
                hold: None,
            },
        )
        .await
        .expect("capture");
    let limit = service
        .cached_limit("haider-code", &alias, "unknown", "fake-model")
        .await
        .expect("cached limit");
    assert_eq!(limit.window, "weekly");
    assert_eq!(limit.resets_at_ms, Some(now_ms + 300_000));
    assert_eq!(limit.source, haider_provider::UsageLimitSource::UsageMeter);
    assert!(!limit.credit_offer);
    assert_eq!(
        http.calls(),
        0,
        "reading the held meter never probes an endpoint"
    );
}

#[tokio::test]
async fn cached_meter_never_substitutes_another_models_weekly_reset() {
    let now_ms = 1_777_075_200_000;
    let http = Arc::new(StubHttp::new([]));
    let service = service_with_clock(
        vec![descriptor("anthropic-oauth", "shared", AuthMethod::OAuth)],
        None,
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        Arc::new(AtomicU64::new(now_ms)),
    );
    let alias = CredentialAlias::new("shared");
    service.cache.lock().await.insert(
        ("anthropic-oauth".to_owned(), alias.clone()),
        MeterCacheEntry {
            fetched_at_ms: now_ms,
            outcome: Ok(MeterReading {
                windows: vec![UsageWindowV1 {
                    window: "seven_day_sonnet".into(),
                    utilization: 1.0,
                    resets_at_ms: Some(now_ms + 600_000),
                    label: None,
                }],
                basis_points: vec![10_000],
                plan: None,
                reset_credits: None,
                previous_resets: vec![],
            }),
            fresh: false,
            token_identity: OpenAiTokenIdentity::default(),
        },
    );
    assert!(
        service
            .cached_limit("anthropic-oauth", &alias, "weekly_opus", "claude-opus-4-6")
            .await
            .is_none()
    );
    let unknown = service
        .cached_limit("anthropic-oauth", &alias, "unknown", "claude-sonnet-4-6")
        .await
        .expect("an unknown window may use the exhausted meter");
    assert_eq!(unknown.window, "weekly_sonnet");
    for model in ["claude-opus-4-6", "claude-haiku-4-5", "unknown-model-alias"] {
        assert!(
            service
                .cached_limit("anthropic-oauth", &alias, "unknown", model)
                .await
                .is_none(),
            "{model} cannot borrow Sonnet's reset"
        );
    }

    {
        let mut cache = service.cache.lock().await;
        let reading = cache
            .get_mut(&("anthropic-oauth".to_owned(), alias.clone()))
            .expect("cached account")
            .outcome
            .as_mut()
            .expect("cached meter");
        reading.windows.extend([
            UsageWindowV1 {
                window: "five_hour".into(),
                utilization: 1.0,
                resets_at_ms: Some(now_ms + 300_000),
                label: None,
            },
            UsageWindowV1 {
                window: "seven_day".into(),
                utilization: 1.0,
                resets_at_ms: Some(now_ms + 900_000),
                label: None,
            },
            UsageWindowV1 {
                window: "seven_day".into(),
                utilization: f64::INFINITY,
                resets_at_ms: Some(now_ms + 7_200_000),
                label: None,
            },
        ]);
        reading.basis_points.extend([10_000, 10_000, 10_000]);
    }
    let shared = service
        .cached_limit("anthropic-oauth", &alias, "unknown", "claude-haiku-4-5")
        .await
        .expect("account-wide exhaustion applies to Haiku");
    assert_eq!(shared.window, "weekly");
    assert_eq!(shared.resets_at_ms, Some(now_ms + 900_000));
    assert_eq!(http.calls(), 0, "cached fallback must not poll upstream");
}

#[tokio::test]
async fn codex_custom_window_header_matches_cached_meter_duration_without_network() {
    let now_ms = 1_777_075_200_000;
    let http = Arc::new(StubHttp::new([]));
    let service = service_with_clock(
        vec![descriptor("openai-oauth", "codex-main", AuthMethod::OAuth)],
        None,
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        Arc::new(AtomicU64::new(now_ms)),
    );
    let alias = CredentialAlias::new("codex-main");
    service.cache.lock().await.insert(
        ("openai-oauth".to_owned(), alias.clone()),
        MeterCacheEntry {
            fetched_at_ms: now_ms,
            outcome: Ok(MeterReading {
                windows: vec![UsageWindowV1 {
                    window: "1h".into(),
                    utilization: 1.0,
                    resets_at_ms: Some(now_ms + 300_000),
                    label: None,
                }],
                basis_points: vec![10_000],
                plan: None,
                reset_credits: None,
                previous_resets: vec![],
            }),
            fresh: false,
            token_identity: OpenAiTokenIdentity::default(),
        },
    );
    let limit = service
        .cached_limit("openai-oauth", &alias, "other(codex_60m)", "fake-model")
        .await
        .expect("the turn header and meter name the same window");
    assert_eq!(limit.window, "other(codex_60m)");
    assert_eq!(limit.resets_at_ms, Some(now_ms + 300_000));
    assert!(
        service
            .cached_limit("openai-oauth", &alias, "weekly", "fake-model")
            .await
            .is_none()
    );
    assert_eq!(http.calls(), 0);
}

/// MUTATION CHECK: route Haider Code through the OAuth-only `meter_for`, use
/// the public float to derive history basis points, or default missing credit
/// balances to zero. Expected runtime failure: LocalOnly/Metered transitions,
/// exact 3900 bp, sample count, or `credits=None` changes.
#[tokio::test]
async fn haider_code_held_plan_is_metered_and_arrival_appends_one_exact_sample() {
    let clock = Arc::new(AtomicU64::new(1_777_075_200_000));
    let service = service_with_clock(
        vec![descriptor("haider-code", "haider-main", AuthMethod::ApiKey)],
        None,
        Arc::new(StubHttp::new([])),
        Arc::clone(&clock),
    );
    let (_root, store) = empty_store().await;

    let before = service.report(&store).await.expect("report before status");
    assert_eq!(before.accounts[0].meter, AccountMeterStateV1::LocalOnly);

    let snapshot = HaiderCodePlanSnapshotV1 {
        plan: Some("go-max".into()),
        plan_label: Some("Go Max".into()),
        weekly_allowance: Some(HaiderCodeWeeklyAllowanceV1 {
            percent_remaining: Some(61.0),
            state: Some(HaiderCodeAllowanceStateV1::Ok),
            resets_at_ms: Some(1_900_000_000_000),
            grace_until_ms: Some(1_900_000_060_000),
        }),
        usage_credits_usd: None,
        auto_topup_enabled: None,
        hold: None,
        models_live: None,
        refresh_after_s: Some(37),
        cached: Some(false),
    };
    service
        .capture_haider_code_plan_status(
            &store,
            CredentialAlias::new("haider-main"),
            snapshot,
            PlanMeterValues {
                weekly_percent_remaining: Some(61),
                credits: None,
                hold: None,
            },
        )
        .await
        .expect("capture plan status");

    let after = service.report(&store).await.expect("report after status");
    assert_eq!(after.accounts[0].plan.as_deref(), Some("go-max"));
    let AccountMeterStateV1::Metered { windows } = &after.accounts[0].meter else {
        panic!("held Haider Code plan must be metered");
    };
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].window, "weekly");
    assert!((windows[0].utilization - 0.39).abs() < 1e-12);

    let day = store
        .usage_history_day("2026-04-25".into())
        .await
        .expect("history read")
        .expect("history day");
    assert_eq!(day.meter_samples.len(), 1);
    let sample = &day.meter_samples[0];
    assert_eq!(sample.account, "haider-main");
    assert_eq!(sample.window, "weekly");
    assert_eq!(sample.basis_points, 3_900);
    assert_eq!(sample.resets_at_ms, Some(1_900_000_000_000));
    assert_eq!(sample.grace_until_ms, Some(1_900_000_060_000));
    assert_eq!(sample.plan.as_deref(), Some("go-max"));
    assert_eq!(sample.credits, None, "absence is not a zero balance");
    assert_eq!(sample.hold, None, "structured hold state is not a balance");
    assert_eq!(sample.stale, Some(false));

    let _ = service.report(&store).await.expect("second report");
    let day = store
        .usage_history_day("2026-04-25".into())
        .await
        .expect("second history read")
        .expect("history day");
    assert_eq!(
        day.meter_samples.len(),
        1,
        "report rendering must not duplicate an arrival sample"
    );
}

#[tokio::test]
async fn prior_resets_fall_back_to_exact_device_journal_timestamps() {
    let now = 1_777_075_200_000;
    let service = service_with_clock(
        vec![descriptor("openai", "billing-key", AuthMethod::ApiKey)],
        None,
        Arc::new(StubHttp::new([])),
        Arc::new(AtomicU64::new(now)),
    );
    let (_root, store) = empty_store().await;
    store
        .append_usage_meter_sample(haider_protocol::usage::UsageHistoryMeterSampleV1 {
            account: "billing-key".into(),
            window: "weekly".into(),
            basis_points: 2_500,
            resets_at_ms: Some(now - 86_400_000),
            grace_until_ms: None,
            sampled_at_ms: now - 172_800_000,
            plan: None,
            credits: None,
            hold: None,
            stale: None,
        })
        .await
        .expect("append prior sample");
    let report = service
        .report(&store)
        .await
        .expect("report before confirmation");
    assert!(
        report.accounts[0].previous_resets.is_empty(),
        "a passed scheduled timestamp alone is not reset history"
    );
    store
        .append_usage_meter_sample(haider_protocol::usage::UsageHistoryMeterSampleV1 {
            account: "billing-key".into(),
            window: "weekly".into(),
            basis_points: 1_000,
            resets_at_ms: Some(now + 6 * 86_400_000),
            grace_until_ms: None,
            sampled_at_ms: now - 1_000,
            plan: None,
            credits: None,
            hold: None,
            stale: None,
        })
        .await
        .expect("append confirming sample");
    let report = service.report(&store).await.expect("report");
    assert_eq!(report.accounts[0].previous_resets.len(), 1);
    let reset = &report.accounts[0].previous_resets[0];
    assert_eq!(reset.reset_at_ms, now - 86_400_000);
    assert_eq!(
        reset.source,
        haider_protocol::usage::UsageResetHistorySourceV1::DeviceJournal
    );
    assert_eq!(reset.window.as_deref(), Some("weekly"));
    assert_eq!(reset.observed_at_ms, Some(now - 1_000));
}

#[tokio::test]
async fn same_millisecond_device_resets_have_stable_window_order() {
    let now = 1_777_075_200_000;
    let service = service_with_clock(
        vec![descriptor("openai", "billing-key", AuthMethod::ApiKey)],
        None,
        Arc::new(StubHttp::new([])),
        Arc::new(AtomicU64::new(now)),
    );
    let (_root, store) = empty_store().await;
    for window in ["weekly", "five_hour"] {
        for (sampled_at_ms, resets_at_ms) in [
            (now - 172_800_000, now - 86_400_000),
            (now - 1_000, now + 86_400_000),
        ] {
            store
                .append_usage_meter_sample(haider_protocol::usage::UsageHistoryMeterSampleV1 {
                    account: "billing-key".into(),
                    window: window.into(),
                    basis_points: 1_000,
                    resets_at_ms: Some(resets_at_ms),
                    grace_until_ms: None,
                    sampled_at_ms,
                    plan: None,
                    credits: None,
                    hold: None,
                    stale: None,
                })
                .await
                .expect("append sample");
        }
    }
    for _ in 0..10 {
        let report = service.report(&store).await.expect("report");
        let windows = report.accounts[0]
            .previous_resets
            .iter()
            .map(|entry| entry.window.as_deref().expect("window"))
            .collect::<Vec<_>>();
        assert_eq!(windows, ["five_hour", "weekly"]);
    }
}

/// MUTATION CHECK: drop `meter.credits` at the capture-to-ledger seam.
/// Expected runtime failure: the raw provider integer no longer reaches the
/// frozen sample verbatim even though classification retained its provenance.
#[tokio::test]
async fn haider_code_integer_credit_arrival_reaches_ledger_verbatim() {
    let clock = Arc::new(AtomicU64::new(1_777_075_200_000));
    let service = service_with_clock(
        vec![descriptor("haider-code", "haider-main", AuthMethod::ApiKey)],
        None,
        Arc::new(StubHttp::new([])),
        clock,
    );
    let (_root, store) = empty_store().await;
    let reading = classify_account_response(
        200,
        br#"{
          "plan":"go",
          "weekly_allowance":{"percent_remaining":61},
          "usage_credits_usd":-17
        }"#,
    );
    let PlanFetchOutcome::Snapshot(reading) = reading else {
        panic!("provider plan snapshot");
    };
    service
        .capture_haider_code_plan_status(
            &store,
            CredentialAlias::new("haider-main"),
            reading.snapshot,
            reading.meter,
        )
        .await
        .expect("capture integer balance");

    let day = store
        .usage_history_day("2026-04-25".into())
        .await
        .expect("history read")
        .expect("history day");
    assert_eq!(day.meter_samples.len(), 1);
    assert_eq!(day.meter_samples[0].basis_points, 3_900);
    assert_eq!(day.meter_samples[0].credits, Some(-17));
}

#[tokio::test]
async fn haider_code_float_percent_is_held_but_never_written_to_history() {
    let clock = Arc::new(AtomicU64::new(1_777_075_200_000));
    let service = service_with_clock(
        vec![descriptor("haider-code", "haider-main", AuthMethod::ApiKey)],
        None,
        Arc::new(StubHttp::new([])),
        clock,
    );
    let (_root, store) = empty_store().await;
    let snapshot = HaiderCodePlanSnapshotV1 {
        plan: Some("go".into()),
        plan_label: None,
        weekly_allowance: Some(HaiderCodeWeeklyAllowanceV1 {
            percent_remaining: Some(61.25),
            state: None,
            resets_at_ms: None,
            grace_until_ms: None,
        }),
        usage_credits_usd: None,
        auto_topup_enabled: None,
        hold: None,
        models_live: None,
        refresh_after_s: None,
        cached: None,
    };
    service
        .capture_haider_code_plan_status(
            &store,
            CredentialAlias::new("haider-main"),
            snapshot,
            PlanMeterValues::default(),
        )
        .await
        .expect("hold float status");

    let report = service.report(&store).await.expect("float report");
    assert!(matches!(
        report.accounts[0].meter,
        AccountMeterStateV1::Metered { .. }
    ));
    assert!(
        store
            .usage_history_day("2026-04-25".into())
            .await
            .expect("history read")
            .is_none(),
        "a float percentage cannot be reconstructed into a ledger sample"
    );
}

/// Review finding (954c integration): an OUT-OF-RANGE provider integer
/// (percent_remaining > 100) must skip the sample, not saturate into a
/// fabricated basis-points value — checked_sub's None arm is load-bearing.
///
/// MUTATION CHECK (executed at review): replace the checked_sub-else-skip
/// with `saturating_sub(..).max(1)` — this pin fails with a fabricated
/// sample where none may exist.
#[tokio::test]
async fn haider_code_out_of_range_percent_never_fabricates_a_sample() {
    let clock = Arc::new(AtomicU64::new(1_777_075_200_000));
    let service = service_with_clock(
        vec![descriptor("haider-code", "haider-main", AuthMethod::ApiKey)],
        None,
        Arc::new(StubHttp::new([])),
        clock,
    );
    let (_root, store) = empty_store().await;
    let snapshot = HaiderCodePlanSnapshotV1 {
        plan: Some("go".into()),
        plan_label: None,
        weekly_allowance: Some(HaiderCodeWeeklyAllowanceV1 {
            percent_remaining: Some(150.0),
            state: None,
            resets_at_ms: None,
            grace_until_ms: None,
        }),
        usage_credits_usd: None,
        auto_topup_enabled: None,
        hold: None,
        models_live: None,
        refresh_after_s: None,
        cached: None,
    };
    service
        .capture_haider_code_plan_status(
            &store,
            CredentialAlias::new("haider-main"),
            snapshot,
            PlanMeterValues {
                weekly_percent_remaining: Some(150),
                credits: None,
                hold: None,
            },
        )
        .await
        .expect("hold out-of-range status");
    assert!(
        store
            .usage_history_day("2026-04-25".into())
            .await
            .expect("history read")
            .is_none(),
        "an out-of-range provider integer must skip, never saturate into bp"
    );
}

/// LAW (oauth_meter_reading_normalizes_and_respects_the_poll_floor): a live
/// anthropic reading lands normalized (60.0 percent → 0.6 fraction, RFC 3339
/// resets → Unix ms), and a second report inside the 180 s floor serves the
/// CACHE — exactly one HTTP call — while a report at the floor refetches.
#[tokio::test]
async fn oauth_meter_reading_normalizes_and_respects_the_poll_floor() {
    let clock = Arc::new(AtomicU64::new(1_000_000));
    let http = Arc::new(StubHttp::new([(
        haider_provider::ANTHROPIC_OAUTH_USAGE_URL.to_owned(),
        (200, ANTHROPIC_LIVE_BODY.as_bytes().to_vec()),
    )]));
    let service = service_with_clock(
        vec![descriptor("anthropic-oauth", "max-sub", AuthMethod::OAuth)],
        Some(Arc::new(StubTokens {
            bytes: b"redacted-test-token".to_vec(),
        })),
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        Arc::clone(&clock),
    );
    let (_root, store) = empty_store().await;
    let report = service.report(&store).await.expect("report");
    let entry = &report.accounts[0];
    assert_eq!(entry.identity.as_deref(), Some("max-sub@example.invalid"));
    assert_eq!(entry.plan, None);
    let AccountMeterStateV1::Metered { windows } = &entry.meter else {
        panic!("expected a metered state, got {:?}", entry.meter);
    };
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].window, "five_hour");
    assert!((windows[0].utilization - 0.6).abs() < 1e-9);
    assert_eq!(windows[0].resets_at_ms, Some(1_785_923_400_833));
    assert_eq!(windows[1].window, "seven_day");
    assert!((windows[1].utilization - 0.12).abs() < 1e-9);
    assert_eq!(http.calls(), 1);
    let history = store
        .usage_history_day("1970-01-01".into())
        .await
        .expect("meter history read")
        .expect("meter history day");
    assert_eq!(
        history
            .meter_samples
            .iter()
            .map(|sample| sample.basis_points)
            .collect::<Vec<_>>(),
        [6_000, 1_200]
    );

    // Inside the floor: served from cache, no second call.
    clock.store(1_000_000 + 179_999, Ordering::SeqCst);
    let cached = service.report(&store).await.expect("cached report");
    assert!(matches!(
        cached.accounts[0].meter,
        AccountMeterStateV1::Metered { .. }
    ));
    assert_eq!(http.calls(), 1, "the poll floor forbids a refetch");
    assert_eq!(
        store
            .usage_history_day("1970-01-01".into())
            .await
            .expect("cached meter history read")
            .expect("cached meter history day")
            .meter_samples
            .len(),
        2,
        "cached report assembly must not duplicate meter samples"
    );

    // At the floor: refetched.
    clock.store(1_000_000 + 180_000, Ordering::SeqCst);
    let _ = service.report(&store).await.expect("refetched report");
    assert_eq!(http.calls(), 2);
    assert_eq!(
        store
            .usage_history_day("1970-01-01".into())
            .await
            .expect("refetched meter history read")
            .expect("refetched meter history day")
            .meter_samples
            .len(),
        4
    );

    // MUTATION CHECK: deriving basis points from a rounded display percent
    // breaks the exact vector; appending cached readings makes the length-2
    // assertion fail before the poll floor expires.
}

/// LAW (meter_failures_are_typed_cached_and_never_hammered): an HTTP 429
/// reading is a typed `unavailable` (`http_429_rate_limited`) that is CACHED like
/// a success — an immediate second report does not hammer the endpoint —
/// and a token-source failure surfaces its own typed reason without any
/// HTTP call.
#[tokio::test]
async fn meter_failures_are_typed_cached_and_never_hammered() {
    let clock = Arc::new(AtomicU64::new(5_000_000));
    let http = Arc::new(StubHttp::new([(
        haider_provider::ANTHROPIC_OAUTH_USAGE_URL.to_owned(),
        (429, b"{}".to_vec()),
    )]));
    let service = service_with_clock(
        vec![descriptor("anthropic-oauth", "max-sub", AuthMethod::OAuth)],
        Some(Arc::new(StubTokens {
            bytes: b"redacted-test-token".to_vec(),
        })),
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        Arc::clone(&clock),
    );
    let (_root, store) = empty_store().await;
    let report = service.report(&store).await.expect("report");
    assert_eq!(
        report.accounts[0].meter,
        AccountMeterStateV1::Unavailable {
            reason: "http_429_rate_limited".into(),
            retry_at_ms: None,
        }
    );
    let again = service.report(&store).await.expect("second report");
    assert_eq!(
        again.accounts[0].meter,
        AccountMeterStateV1::Unavailable {
            reason: "http_429_rate_limited".into(),
            retry_at_ms: None,
        }
    );
    assert_eq!(http.calls(), 1, "failures are cached, not hammered");

    let failing = service_with_clock(
        vec![descriptor("kimi-oauth", "kimi-main", AuthMethod::OAuth)],
        Some(Arc::new(FailingTokens)),
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        clock,
    );
    let report = failing.report(&store).await.expect("report");
    assert_eq!(
        report.accounts[0].meter,
        AccountMeterStateV1::Unavailable {
            reason: "credential_unavailable".into(),
            retry_at_ms: None,
        }
    );
    assert_eq!(http.calls(), 1, "no HTTP without a token");
}

#[tokio::test]
async fn rate_limit_retry_after_is_published_as_an_exact_retry_instant() {
    let clock = Arc::new(AtomicU64::new(5_000_000));
    let http = Arc::new(
        StubHttp::new([(
            haider_provider::ANTHROPIC_OAUTH_USAGE_URL.to_owned(),
            (429, b"{}".to_vec()),
        )])
        .with_retry_after("30"),
    );
    let service = service_with_clock(
        vec![descriptor("anthropic-oauth", "max-sub", AuthMethod::OAuth)],
        Some(Arc::new(StubTokens {
            bytes: b"redacted-test-token".to_vec(),
        })),
        http,
        clock,
    );
    let (_root, store) = empty_store().await;
    let report = service.report(&store).await.expect("report");
    assert_eq!(
        report.accounts[0].meter,
        AccountMeterStateV1::Unavailable {
            reason: "http_429_rate_limited".into(),
            retry_at_ms: Some(5_030_000),
        }
    );
}

#[tokio::test]
async fn authorization_failures_publish_specific_relogin_reasons() {
    for (status, expected) in [
        (401, "credential_expired"),
        (403, "http_403_forbidden_relogin"),
    ] {
        let http = Arc::new(StubHttp::new([(
            haider_provider::ANTHROPIC_OAUTH_USAGE_URL.to_owned(),
            (status, b"{}".to_vec()),
        )]));
        let service = service_with_clock(
            vec![descriptor(
                "anthropic-oauth",
                "stale-subscription",
                AuthMethod::OAuth,
            )],
            Some(Arc::new(StubTokens {
                bytes: b"redacted-test-token".to_vec(),
            })),
            http,
            Arc::new(AtomicU64::new(5_000_000)),
        );
        let (_root, store) = empty_store().await;
        let report = service.report(&store).await.expect("report");
        assert_eq!(
            report.accounts[0].meter,
            AccountMeterStateV1::Unavailable {
                reason: expected.into(),
                retry_at_ms: None,
            }
        );
    }
}

struct ApplyHttp {
    post: std::sync::Mutex<Vec<(String, Option<String>, serde_json::Value)>>,
    status: u16,
    response_body: Vec<u8>,
    retry_after: Option<String>,
}

impl ApplyHttp {
    fn replying(status: u16, body: &[u8]) -> Self {
        Self {
            post: std::sync::Mutex::new(Vec::new()),
            status,
            response_body: body.to_vec(),
            retry_after: None,
        }
    }

    fn posts(&self) -> usize {
        self.post.lock().expect("post capture").len()
    }
}

#[async_trait::async_trait]
impl UsageMeterHttp for ApplyHttp {
    async fn get(
        &self,
        _url: &str,
        _bearer: &SecretHandle,
        _extra_headers: &[(&'static str, &'static str)],
        _chatgpt_account_id: Option<&str>,
    ) -> Result<super::UsageMeterHttpResponse, MeterUnavailable> {
        Err(MeterUnavailable::new("unexpected_get"))
    }

    async fn post_json(
        &self,
        url: &str,
        _bearer: &SecretHandle,
        _extra_headers: &[(&'static str, &'static str)],
        chatgpt_account_id: Option<&str>,
        body: &serde_json::Value,
    ) -> Result<super::UsageMeterHttpResponse, MeterUnavailable> {
        self.post.lock().expect("post capture").push((
            url.to_owned(),
            chatgpt_account_id.map(str::to_owned),
            body.clone(),
        ));
        Ok(super::UsageMeterHttpResponse {
            status: self.status,
            body: self.response_body.clone(),
            retry_after: self.retry_after.clone(),
        })
    }
}

#[tokio::test]
async fn reset_apply_uses_verified_endpoint_account_scope_and_idempotency_key() {
    let http = Arc::new(ApplyHttp::replying(
        200,
        br#"{"code":"reset","windows_reset":2}"#,
    ));
    let service = service_with_clock(
        vec![openai_descriptor(
            "work-chatgpt",
            "redacted-account-coordinate",
        )],
        Some(Arc::new(StubTokens {
            bytes: b"redacted-test-token".to_vec(),
        })),
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        Arc::new(AtomicU64::new(9_000_000)),
    );
    assert_eq!(
        service
            .apply_reset(
                &CredentialAlias::new("work-chatgpt"),
                "approval-idempotency-key"
            )
            .await
            .expect("apply reset"),
        2
    );
    let post = http.post.lock().expect("post capture");
    assert_eq!(post.len(), 1);
    assert_eq!(post[0].0, haider_provider::OPENAI_OAUTH_RESET_CONSUME_URL);
    assert_eq!(post[0].1.as_deref(), Some("redacted-account-coordinate"));
    assert_eq!(
        post[0].2,
        serde_json::json!({"redeem_request_id": "approval-idempotency-key"})
    );
}

#[tokio::test]
async fn bound_reset_rejects_changed_id_or_incarnation_before_post() {
    let http = Arc::new(ApplyHttp::replying(
        200,
        br#"{"code":"reset","windows_reset":1}"#,
    ));
    let service = reset_apply_service(
        Arc::clone(&http),
        openai_descriptor("work-chatgpt", "workspace-b"),
    );
    let alias = CredentialAlias::new("work-chatgpt");
    let mut binding = service.reset_binding(&alias).expect("current binding");
    binding.account_id = "workspace-a".into();
    assert_eq!(
        service
            .apply_bound_reset(&alias, "approval-old", &binding)
            .await
            .expect_err("changed account id")
            .reason,
        "account_changed"
    );
    binding.account_id = "workspace-b".into();
    binding.incarnation += 1;
    assert_eq!(
        service
            .apply_bound_reset(&alias, "approval-old", &binding)
            .await
            .expect_err("changed incarnation")
            .reason,
        "account_changed"
    );
    assert_eq!(http.posts(), 0);
}

struct PausingTokens {
    entered: Arc<tokio::sync::Barrier>,
    release: Arc<tokio::sync::Barrier>,
}

#[async_trait::async_trait]
impl MeterTokenSource for PausingTokens {
    async fn bearer(
        &self,
        _descriptor: &CredentialDescriptor,
    ) -> Result<SecretHandle, MeterUnavailable> {
        self.entered.wait().await;
        self.release.wait().await;
        Ok(secret(b"synthetic-token"))
    }
}

#[tokio::test]
async fn bound_reset_rechecks_replacement_or_removal_after_token_resolution() {
    for change in ["incarnation", "account_id", "subject_hash", "remove"] {
        let descriptors = snapshot(vec![openai_descriptor("work-chatgpt", "workspace-a")]);
        let entered = Arc::new(tokio::sync::Barrier::new(2));
        let release = Arc::new(tokio::sync::Barrier::new(2));
        let http = Arc::new(ApplyHttp::replying(
            200,
            br#"{"code":"reset","windows_reset":1}"#,
        ));
        let service = super::UsageReportService::with_clock(
            Arc::clone(&descriptors),
            Some(Arc::new(PausingTokens {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            })),
            Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
            Box::new(|| 9_000_000),
        );
        let alias = CredentialAlias::new("work-chatgpt");
        let binding = service.reset_binding(&alias).expect("original binding");
        let mutate = async {
            entered.wait().await;
            {
                let mut rows = descriptors.lock().expect("snapshot lock");
                if change == "remove" {
                    rows.clear();
                } else {
                    if change == "account_id" {
                        rows[0] = openai_descriptor("work-chatgpt", "workspace-b");
                    } else if change == "subject_hash" {
                        rows[0]
                            .account_identity
                            .as_mut()
                            .expect("identity")
                            .subject_hash = Some("another-member-of-the-same-workspace".into());
                    } else {
                        rows[0].incarnation = binding.incarnation + 1;
                    }
                }
            }
            release.wait().await;
        };
        let (result, ()) = tokio::join!(
            service.apply_bound_reset(&alias, "approval-old", &binding),
            mutate,
        );
        assert_eq!(result.expect_err("stale binding").reason, "account_changed");
        assert_eq!(http.posts(), 0, "change={change}");
    }
}

#[tokio::test]
async fn reset_binding_requires_subject_and_survives_same_account_refresh() {
    let alias = CredentialAlias::new("work-chatgpt");
    let mut row = openai_descriptor(alias.as_str(), "workspace-a");
    let descriptors = snapshot(vec![row.clone()]);
    let http = Arc::new(ApplyHttp::replying(
        200,
        br#"{"code":"reset","windows_reset":1}"#,
    ));
    let service = super::UsageReportService::with_clock(
        Arc::clone(&descriptors),
        Some(Arc::new(StubTokens {
            bytes: b"synthetic-token".to_vec(),
        })),
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        Box::new(|| 9_000_000),
    );
    let binding = service.reset_binding(&alias).expect("bound principal");
    row.account_identity.as_mut().expect("identity").captured_at += 1;
    row.credential_digest = Some("rotated-synthetic-refresh".into());
    *descriptors.lock().expect("snapshot") = vec![row];
    service
        .apply_bound_reset(&alias, "same-member", &binding)
        .await
        .expect("same principal refresh");
    assert_eq!(http.posts(), 1);

    descriptors.lock().expect("snapshot")[0]
        .account_identity
        .as_mut()
        .expect("identity")
        .subject_hash = None;
    assert!(
        service.reset_binding(&alias).is_none(),
        "legacy unbound record cannot mint a reset approval"
    );
    assert_eq!(
        service
            .apply_bound_reset(&alias, "legacy", &binding)
            .await
            .expect_err("unbound record")
            .reason,
        "account_changed"
    );
    assert_eq!(http.posts(), 1);
}

#[tokio::test]
async fn reset_apply_idempotent_replay_accepts_already_redeemed_without_a_count() {
    let http = Arc::new(ApplyHttp::replying(200, br#"{"code":"already_redeemed"}"#));
    let service = service_with_clock(
        vec![openai_descriptor(
            "work-chatgpt",
            "redacted-account-coordinate",
        )],
        Some(Arc::new(StubTokens {
            bytes: b"redacted-test-token".to_vec(),
        })),
        http,
        Arc::new(AtomicU64::new(9_000_000)),
    );
    assert_eq!(
        service
            .apply_reset(
                &CredentialAlias::new("work-chatgpt"),
                "approval-idempotency-key"
            )
            .await
            .expect("idempotent replay"),
        0
    );
}

fn reset_apply_service(
    http: Arc<ApplyHttp>,
    descriptor: CredentialDescriptor,
) -> UsageReportService {
    service_with_clock(
        vec![descriptor],
        Some(Arc::new(StubTokens {
            bytes: b"redacted-test-token".to_vec(),
        })),
        http,
        Arc::new(AtomicU64::new(9_000_000)),
    )
}

/// Pins every typed apply failure: the auth/rate-limit reasons are shared
/// with the meter, other statuses and provider codes stay distinct.
#[tokio::test]
async fn reset_apply_failures_are_typed_and_bounded() {
    for (status, body, retry_after, expected, expected_retry_at) in [
        (401, &b"{}"[..], None, "credential_expired", None),
        (403, &b"{}"[..], None, "http_403_forbidden_relogin", None),
        (
            429,
            &b"{}"[..],
            Some("30"),
            "http_429_rate_limited",
            Some(9_030_000),
        ),
        (500, &b"{}"[..], None, "http_status_500", None),
        (200, &b"not json"[..], None, "malformed_response", None),
        (
            200,
            &br#"{"code":"nothing_to_reset"}"#[..],
            None,
            "no_eligible_window",
            None,
        ),
        (
            200,
            &br#"{"code":"no_credit"}"#[..],
            None,
            "no_reset_credit",
            None,
        ),
        (
            200,
            &br#"{"code":"surprise"}"#[..],
            None,
            "unexpected_response",
            None,
        ),
    ] {
        let mut http = ApplyHttp::replying(status, body);
        http.retry_after = retry_after.map(str::to_owned);
        let http = Arc::new(http);
        let service = reset_apply_service(
            Arc::clone(&http),
            openai_descriptor("work-chatgpt", "redacted-account-coordinate"),
        );
        let error = service
            .apply_reset(&CredentialAlias::new("work-chatgpt"), "approval-key")
            .await
            .expect_err("typed failure");
        assert_eq!(error.reason, expected, "status {status}");
        assert_eq!(error.retry_at_ms, expected_retry_at, "status {status}");
        assert_eq!(http.posts(), 1, "exactly one consume request");
    }
}

#[tokio::test]
async fn reset_apply_refuses_unsupported_accounts_before_any_request() {
    for (descriptor, expected) in [
        (
            descriptor("anthropic-oauth", "max-sub", AuthMethod::OAuth),
            "provider_reset_not_supported",
        ),
        (
            descriptor("openai-oauth", "max-sub", AuthMethod::ApiKey),
            "provider_reset_not_supported",
        ),
        (
            descriptor("openai-oauth", "max-sub", AuthMethod::OAuth),
            "credential_identity_incomplete",
        ),
    ] {
        let http = Arc::new(ApplyHttp::replying(200, br#"{"code":"reset"}"#));
        let service = reset_apply_service(Arc::clone(&http), descriptor);
        let error = service
            .apply_reset(&CredentialAlias::new("max-sub"), "approval-key")
            .await
            .expect_err("refused");
        assert_eq!(error.reason, expected);
        assert_eq!(http.posts(), 0, "no consume request may be sent");
    }
    let service = reset_apply_service(
        Arc::new(ApplyHttp::replying(200, b"{}")),
        descriptor("openai-oauth", "api-key", AuthMethod::ApiKey),
    );
    assert!(!service.reset_apply_supported(&CredentialAlias::new("api-key")));
    assert!(!service.reset_apply_supported(&CredentialAlias::new("missing")));
}

fn jwt_with_claims(claims: &serde_json::Value) -> Vec<u8> {
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(claims.to_string().as_bytes());
    format!("{header}.{payload}.unsigned-test-signature").into_bytes()
}

/// LAW (openai_token_claims_supply_email_and_plan_with_meter_precedence):
/// the openai-oauth access token's JWT payload decodes (unverified, display
/// only) into email (top-level, with the `https://api.openai.com/profile`
/// fallback) and `chatgpt_plan_type`; in the report the JWT email replaces
/// the descriptor identity, the meter's own `plan_type` beats the JWT plan,
/// and a malformed token degrades to descriptor identity — never an error.
#[tokio::test]
async fn openai_token_claims_supply_email_and_plan_with_meter_precedence() {
    // Pure decode: top-level email + auth plan.
    let identity = openai_token_identity(&jwt_with_claims(&serde_json::json!({
        "email": "person@example.invalid",
        "https://api.openai.com/auth": {"chatgpt_plan_type": "pro"}
    })));
    assert_eq!(
        identity,
        OpenAiTokenIdentity {
            email: Some("person@example.invalid".into()),
            plan: Some("pro".into()),
        }
    );
    // Profile fallback when the top-level email is absent.
    let identity = openai_token_identity(&jwt_with_claims(&serde_json::json!({
        "https://api.openai.com/profile": {"email": "fallback@example.invalid"}
    })));
    assert_eq!(identity.email.as_deref(), Some("fallback@example.invalid"));
    // Malformed input is None-shaped, never a panic.
    assert_eq!(
        openai_token_identity(b"not-a-jwt"),
        OpenAiTokenIdentity::default()
    );

    // Service precedence: wham plan_type ("plus") beats the JWT plan
    // ("pro"); the JWT email replaces the descriptor identity.
    let wham = br#"{"plan_type":"plus","rate_limit":{"primary_window":{"used_percent":6,"reset_at":1738300000,"limit_window_seconds":18000}}}"#;
    let http = Arc::new(StubHttp::new([(
        haider_provider::OPENAI_OAUTH_USAGE_URL.to_owned(),
        (200, wham.to_vec()),
    )]));
    let coordinate =
        haider_provider::openai_user_account_coordinate("person", Some("chatgpt-account-123"));
    let service = service_with_clock(
        vec![openai_descriptor("work-chatgpt", &coordinate)],
        Some(Arc::new(StubTokens {
            bytes: jwt_with_claims(&serde_json::json!({
                "email": "person@example.invalid",
                "https://api.openai.com/auth": {"chatgpt_plan_type": "pro"}
            })),
        })),
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        Arc::new(AtomicU64::new(9_000_000)),
    );
    let (_root, store) = empty_store().await;
    let report = service.report(&store).await.expect("report");
    let entry = &report.accounts[0];
    assert_eq!(entry.identity.as_deref(), Some("person@example.invalid"));
    assert_eq!(entry.plan.as_deref(), Some("plus"), "meter plan wins");
    assert!(matches!(entry.meter, AccountMeterStateV1::Metered { .. }));
    let requests = http.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].2.as_deref(), Some("chatgpt-account-123"));
    assert!(
        requests[0]
            .1
            .contains(&("originator", haider_provider::OPENAI_OAUTH_USAGE_ORIGINATOR))
    );
}

#[tokio::test]
async fn openai_meter_enriches_reset_inventory_from_the_verified_detail_endpoint() {
    let usage = br#"{
        "plan_type":"plus",
        "rate_limit":{"primary_window":{"used_percent":41,"reset_at":1790662309,"limit_window_seconds":604800}},
        "rate_limit_reset_credits":{"available_count":1,"applicable_available_count":1}
    }"#;
    let details = br#"{
        "available_count":1,
        "applicable_available_count":1,
        "total_earned_count":3,
        "used_count":2,
        "remaining_count":1,
        "credits":[]
    }"#;
    let http = Arc::new(StubHttp::new([
        (
            haider_provider::OPENAI_OAUTH_USAGE_URL.to_owned(),
            (200, usage.to_vec()),
        ),
        (
            haider_provider::OPENAI_OAUTH_RESET_CREDITS_URL.to_owned(),
            (200, details.to_vec()),
        ),
    ]));
    let service = service_with_clock(
        vec![openai_descriptor(
            "work-chatgpt",
            "redacted-account-coordinate",
        )],
        Some(Arc::new(StubTokens {
            bytes: b"redacted-test-token".to_vec(),
        })),
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        Arc::new(AtomicU64::new(9_000_000)),
    );
    let (_root, store) = empty_store().await;
    let report = service.report(&store).await.expect("report");
    let AccountMeterStateV1::Metered { windows } = &report.accounts[0].meter else {
        panic!("OpenAI weekly usage must be metered");
    };
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].window, "weekly");
    assert!((windows[0].utilization - 0.41).abs() < 1e-12);
    let credits = report.accounts[0]
        .reset_credits
        .as_ref()
        .expect("reset credits");
    assert_eq!(credits.available_count, 1);
    assert_eq!(credits.total_earned_count, Some(3));
    assert_eq!(credits.used_count, Some(2));
    assert_eq!(credits.remaining_count, Some(1));
    assert!(credits.apply_supported);
    assert_eq!(http.calls(), 2);
}

/// The WHAM request must never guess an OpenAI organization or omit the
/// ID-token-derived ChatGPT account coordinate. Missing identity fails before
/// HTTP and remains branchable in the report row.
#[tokio::test]
async fn openai_meter_requires_the_chatgpt_account_id_claim_before_http() {
    let http = Arc::new(StubHttp::new([(
        haider_provider::OPENAI_OAUTH_USAGE_URL.to_owned(),
        (200, b"{}".to_vec()),
    )]));
    let service = service_with_clock(
        vec![descriptor(
            "openai-oauth",
            "missing-account",
            AuthMethod::OAuth,
        )],
        Some(Arc::new(StubTokens {
            bytes: b"redacted-test-token".to_vec(),
        })),
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        Arc::new(AtomicU64::new(9_000_000)),
    );
    let (_root, store) = empty_store().await;
    let report = service.report(&store).await.expect("typed report");
    assert_eq!(
        report.accounts[0].meter,
        AccountMeterStateV1::Unavailable {
            reason: "credential_identity_incomplete".into(),
            retry_at_ms: None,
        }
    );
    assert_eq!(
        http.calls(),
        0,
        "missing account identity fails before HTTP"
    );
}

#[test]
fn attributed_history_costs_require_a_known_provider_model_pair() {
    let row = |provider: &str| UsageHistoryModelTotalV1 {
        model: "gpt-5.2".into(),
        provider: provider.into(),
        requests: 1,
        input_tokens: 1_000_000,
        output_tokens: 100_000,
        cache_read_tokens: 100_000,
        reasoning_tokens: 10_000,
        est_cost_microusd: None,
    };
    let mut days = vec![UsageHistoryRangeDayV1 {
        date: "2026-08-28".into(),
        total: None,
        models: vec![row("openai-oauth"), row("custom-openai-compatible")],
    }];
    enrich_usage_history_costs(&mut days);
    assert!(
        days[0].models[0]
            .est_cost_microusd
            .is_some_and(|cost| cost > 0),
        "a registered provider/model pair is priced"
    );
    assert_eq!(
        days[0].models[1].est_cost_microusd, None,
        "a custom provider never inherits economics from the model slug"
    );
}

fn envelope(
    seq: u64,
    run: Option<&str>,
    agent: Option<&str>,
    committed_at_ms: u64,
    payload: serde_json::Value,
) -> RawEnvelope {
    EventEnvelope {
        schema_version: haider_protocol::envelope::SCHEMA_VERSION,
        event_id: EventId::new(format!("ev-{seq}")),
        seq,
        session_id: SessionId::new("s-usage"),
        branch_id: None,
        run_id: run.map(RunId::new),
        agent_id: agent.map(AgentId::new),
        device_id: DeviceId::new("d-test"),
        authority_epoch: 1,
        worker_generation: 1,
        causation_id: None,
        correlation_id: None,
        committed_at_ms,
        render: RenderTargets {
            ui: true,
            durable: true,
            prompt: PromptRender::Verbatim,
        },
        payload: payload.into(),
    }
}

fn usage_payload(usage: Usage) -> serde_json::Value {
    serde_json::to_value(EventPayload::Usage(usage)).expect("usage payload")
}

fn plain_usage(input: u64, output: u64, account: &str) -> Usage {
    Usage {
        input,
        output,
        reasoning: 0,
        cached: 0,
        source: UsageSource::ProviderReported,
        account: Some(CredentialAlias::new(account)),
        accounts: Vec::new(),
        normalized: None,
        scope: Some(account_scope(account)),
        cache_cost: None,
        request: None,
    }
}

fn account_scope(account: &str) -> UsageScope {
    let metered = account == "billing-key";
    UsageScope {
        provider: if metered { "openai" } else { "anthropic-oauth" }.into(),
        model: if metered {
            "gpt-5.2"
        } else {
            "claude-sonnet-4-5"
        }
        .into(),
        account_scope: Some(CredentialAlias::new(account)),
        auth_scope: if metered {
            "api_key"
        } else {
            "oauth_subscription"
        }
        .into(),
        api_family: None,
        effort: None,
        speed: None,
        cache_epoch: "usage-report-fixture".into(),
        stable_prefix_tokens: 0,
        cache_boundaries: None,
        request_kind: UsageRequestKind::MainTurn,
        run: None,
        agent: None,
        prefix_digests: None,
    }
}

fn completed_tool(name: &str, args: serde_json::Value) -> serde_json::Value {
    serde_json::to_value(EventPayload::Item(
        haider_protocol::item::ItemEvent::Completed {
            item_id: haider_protocol::ids::ItemId::new("it-1"),
            item: haider_protocol::item::TurnItem::ToolCall {
                call_id: "c-1".into(),
                name: name.into(),
                args,
                status: haider_protocol::item::ToolStatus::Completed,
                activity: None,
            },
        },
    ))
    .expect("item payload")
}

/// LAW (session_folder_attributes_tokens_cost_duration_and_loc): the
/// journal fold takes the LAST cumulative usage snapshot per (run, agent)
/// (never a sum of snapshots), prices each chunk under the model active
/// when it committed (`model_selected` switches later chunks), splits
/// rotation subtotals per account, counts lines only from COMPLETED fs
/// receipts, skips unattributed usage — and session count, span, and LOC
/// attribute to the dominant account.
#[test]
fn session_folder_attributes_tokens_cost_duration_and_loc() {
    let mut folder = SessionFolder::new("claude-sonnet-4-5");
    // Run 1, head agent: cumulative snapshots — the last one wins.
    folder.push(&envelope(
        1,
        Some("r-1"),
        None,
        1_000,
        usage_payload(plain_usage(400_000, 3_000, "personal-max")),
    ));
    folder.push(&envelope(
        2,
        Some("r-1"),
        None,
        2_000,
        usage_payload(plain_usage(1_000_000, 100_000, "personal-max")),
    ));
    // Same run, a SUBAGENT: its own cumulative lane, additive to the head's.
    folder.push(&envelope(
        3,
        Some("r-1"),
        Some("a-child"),
        3_000,
        usage_payload(plain_usage(200_000, 10_000, "personal-max")),
    ));
    // Completed fs receipts count lines; a failed one must not.
    folder.push(&envelope(
        4,
        Some("r-1"),
        None,
        4_000,
        completed_tool(
            "fs_edit",
            serde_json::json!({"path":"src/lib.rs","edits":[{"old":"a\n","new":"b\nc\nd\n"}]}),
        ),
    ));
    folder.push(&envelope(
        5,
        Some("r-1"),
        None,
        5_000,
        completed_tool(
            "fs_write",
            serde_json::json!({"path":"new.rs","content":"x\ny\n"}),
        ),
    ));
    folder.push(&envelope(
        6,
        Some("r-1"),
        None,
        6_000,
        serde_json::to_value(EventPayload::Item(
            haider_protocol::item::ItemEvent::Completed {
                item_id: haider_protocol::ids::ItemId::new("it-2"),
                item: haider_protocol::item::TurnItem::ToolCall {
                    call_id: "c-2".into(),
                    name: "fs_edit".into(),
                    args: serde_json::json!({"edits":[{"old":"zzz\n","new":"qqq\n"}]}),
                    status: haider_protocol::item::ToolStatus::Failed,
                    activity: None,
                },
            },
        ))
        .expect("failed item"),
    ));
    // Model switch: LATER usage prices under gpt-5.2.
    folder.push(&envelope(
        7,
        None,
        None,
        7_000,
        ModelSelected {
            selection_epoch: None,
            provider: "openai".into(),
            model_catalog_key: None,
            model: "gpt-5.2".into(),
            route_only: false,
            cleared_account_pin: None,
            cleared_provider_endpoint: None,
            output_budget_clamp: None,
        }
        .to_payload_value()
        .expect("model selected"),
    ));
    // Run 2 under the new model, with rotation subtotals across accounts.
    folder.push(&envelope(
        8,
        Some("r-2"),
        None,
        8_000,
        usage_payload(Usage {
            input: 3_000_000,
            output: 300_000,
            reasoning: 0,
            cached: 0,
            source: UsageSource::ProviderReported,
            account: None,
            accounts: vec![
                AccountUsage {
                    account: CredentialAlias::new("personal-max"),
                    input: 1_000_000,
                    output: 100_000,
                    reasoning: 0,
                    cached: 0,
                    source: UsageSource::ProviderReported,
                    normalized: None,
                    scope: Some(account_scope("personal-max")),
                    cache_cost: None,
                },
                AccountUsage {
                    account: CredentialAlias::new("billing-key"),
                    input: 2_000_000,
                    output: 200_000,
                    reasoning: 0,
                    cached: 0,
                    source: UsageSource::ProviderReported,
                    normalized: None,
                    scope: Some(account_scope("billing-key")),
                    cache_cost: None,
                },
            ],
            normalized: None,
            scope: None,
            cache_cost: None,
            request: None,
        }),
    ));
    // Unattributed usage: no account, no subtotals — skipped, not invented.
    folder.push(&envelope(
        9,
        Some("r-3"),
        None,
        9_000,
        usage_payload(Usage {
            input: 999,
            output: 999,
            reasoning: 0,
            cached: 0,
            source: UsageSource::Estimated,
            account: None,
            accounts: Vec::new(),
            normalized: None,
            scope: None,
            cache_cost: None,
            request: None,
        }),
    ));

    let stats = folder.finish();
    assert_eq!(stats.last_committed_at_ms, 9_000);
    assert_eq!(stats.lines_added, 5, "3 patched + 2 written");
    assert_eq!(stats.lines_removed, 1, "failed receipts never count");

    let max = &stats.tokens[&CredentialAlias::new("personal-max")];
    // Head lane last snapshot (1M/100k) + subagent lane (200k/10k) +
    // rotation subtotal (1M/100k).
    assert_eq!(max.input, 2_200_000);
    assert_eq!(max.output, 210_000);
    // Subscription usage is intentionally token-only: API-list pricing is
    // not presented as a charge against a flat plan.
    assert_eq!(max.est_cost_usd, None);
    let billing = &stats.tokens[&CredentialAlias::new("billing-key")];
    assert_eq!(billing.input, 2_000_000);
    let billing_cost = billing.est_cost_usd.expect("priced");
    assert!(((2.5 + 2.0) - billing_cost).abs() < 1e-9);
    assert_eq!(stats.tokens.len(), 2, "unattributed usage joins no account");

    // Attribution: billing-key dominates (2.2M vs 2.41M magnitudes —
    // personal-max: 2.2M + 210k = 2.41M; billing: 2.2M) — recompute:
    // personal-max magnitude 2_410_000, billing 2_200_000 → personal-max
    // is dominant and takes the session, span, and LOC.
    let mut totals = HashMap::new();
    attribute_session(&mut totals, 500, stats);
    let max_totals = &totals[&CredentialAlias::new("personal-max")];
    assert_eq!(max_totals.sessions, 1);
    assert_eq!(max_totals.total_duration_ms, 8_500, "9_000 - created 500");
    assert_eq!(max_totals.lines_added, 5);
    assert_eq!(max_totals.lines_removed, 1);
    let billing_totals = &totals[&CredentialAlias::new("billing-key")];
    assert_eq!(billing_totals.sessions, 0);
    assert_eq!(billing_totals.total_duration_ms, 0);
    assert_eq!(billing_totals.lines_added, 0);
}

/// CM1 session fold law: changing account/auth attribution during rotation
/// does not fork a cumulative request lane, while compaction is a distinct
/// additive lane under the exact cache-domain key.
#[test]
fn cm1_session_folder_uses_latest_full_cache_lane_snapshot() {
    let account = CredentialAlias::new("billing-key");
    let usage = |logical: u64,
                 uncached: u64,
                 read: u64,
                 request_kind: UsageRequestKind,
                 scope_account: &str,
                 auth: &str| Usage {
        input: logical,
        output: 10,
        reasoning: 0,
        cached: read,
        source: UsageSource::ProviderReported,
        account: Some(account.clone()),
        accounts: Vec::new(),
        normalized: Some(NormalizedUsage {
            logical_input: logical,
            uncached_input: uncached,
            cache_read_input: read,
            billed_output: 10,
            cache_status: CacheStatAvailability::Present,
            cache_telemetry_input: logical,
            ..NormalizedUsage::default()
        }),
        scope: Some(UsageScope {
            provider: "openai".into(),
            model: "gpt-5".into(),
            account_scope: Some(CredentialAlias::new(scope_account)),
            auth_scope: auth.into(),
            api_family: None,
            effort: None,
            speed: None,
            cache_epoch: "epoch-a".into(),
            stable_prefix_tokens: 0,
            cache_boundaries: None,
            request_kind,
            run: Some(RunId::new("run-cache")),
            agent: None,
            prefix_digests: None,
        }),
        cache_cost: Some(CacheCostEstimate {
            input_with_cache_usd: logical as f64 / 1_000_000.0,
            input_without_cache_usd: logical as f64 / 500_000.0,
            estimated_savings_usd: logical as f64 / 1_000_000.0,
            explicit_storage_usd: 0.0,
        }),
        request: None,
    };

    let mut folder = SessionFolder::new("gpt-5");
    folder.push(&envelope(
        1,
        Some("run-cache"),
        None,
        1,
        usage_payload(usage(
            500,
            100,
            400,
            UsageRequestKind::MainTurn,
            "first",
            "api_key",
        )),
    ));
    folder.push(&envelope(
        2,
        Some("run-cache"),
        None,
        2,
        usage_payload(usage(
            1_000,
            200,
            800,
            UsageRequestKind::MainTurn,
            "rotated",
            "oauth",
        )),
    ));
    folder.push(&envelope(
        3,
        Some("run-cache"),
        None,
        3,
        usage_payload(usage(
            100,
            100,
            0,
            UsageRequestKind::Compaction,
            "rotated",
            "oauth",
        )),
    ));

    let stats = folder.finish();
    let totals = &stats.tokens[&account];
    assert_eq!(totals.input, 1_100, "first main snapshot was replaced");
    assert_eq!(totals.cache.logical_input_tokens, 1_100);
    assert_eq!(totals.cache.uncached_input_tokens, 300);
    assert_eq!(totals.cache.cache_read_tokens, 800);
    assert_eq!(totals.cache.breakdowns.len(), 2);
    assert!(totals.cache.breakdowns.iter().any(|breakdown| {
        breakdown.request_kind == UsageRequestKind::Compaction
            && breakdown.logical_input_tokens == 100
    }));
}

#[test]
fn cache_requests_fold_by_ordinal_with_response_local_counters() {
    let account = CredentialAlias::new("billing-key");
    let request_usage = |ordinal: u64, logical: u64, output: u64| RequestUsage {
        ordinal,
        input: logical,
        output,
        reasoning: None,
        cached: Some(0),
        source: UsageSource::ProviderReported,
        account: Some(account.clone()),
        normalized: Some(NormalizedUsage {
            logical_input: logical,
            uncached_input: logical,
            cache_read_input: 0,
            billed_output: output,
            cache_status: CacheStatAvailability::Present,
            cache_telemetry_input: logical,
            ..NormalizedUsage::default()
        }),
        cache_cost: None,
        cache: None,
        orchestration: None,
    };
    let cumulative = |logical: u64, output: u64, request: RequestUsage| Usage {
        input: logical,
        output,
        reasoning: 0,
        cached: 0,
        source: UsageSource::ProviderReported,
        account: Some(account.clone()),
        accounts: Vec::new(),
        normalized: Some(NormalizedUsage {
            logical_input: logical,
            uncached_input: logical,
            cache_read_input: 0,
            billed_output: output,
            cache_status: CacheStatAvailability::Present,
            cache_telemetry_input: logical,
            ..NormalizedUsage::default()
        }),
        scope: Some(UsageScope {
            provider: "openai".into(),
            model: "gpt-5.6-terra".into(),
            account_scope: Some(account.clone()),
            auth_scope: "api_key".into(),
            api_family: None,
            effort: None,
            speed: None,
            cache_epoch: "epoch-request-local".into(),
            stable_prefix_tokens: 4_096,
            cache_boundaries: None,
            request_kind: UsageRequestKind::MainTurn,
            run: Some(RunId::new("run-request-local")),
            agent: None,
            prefix_digests: None,
        }),
        cache_cost: None,
        request: Some(request),
    };

    let mut folder = SessionFolder::new("gpt-5.6-terra");
    folder.push(&envelope(
        1,
        Some("run-request-local"),
        None,
        1,
        usage_payload(cumulative(100, 10, request_usage(1, 100, 10))),
    ));
    folder.push(&envelope(
        2,
        Some("run-request-local"),
        None,
        2,
        usage_payload(cumulative(300, 30, request_usage(2, 200, 20))),
    ));
    let mut unavailable_request = request_usage(3, 50, 5);
    unavailable_request.normalized = None;
    let mut unavailable_cumulative = cumulative(350, 35, unavailable_request);
    unavailable_cumulative.normalized = None;
    folder.push(&envelope(
        3,
        Some("run-request-local"),
        None,
        3,
        usage_payload(unavailable_cumulative),
    ));

    let stats = folder.finish();
    let totals = &stats.tokens[&account];
    assert_eq!(totals.input, 350, "request-local input is summed once");
    assert_eq!(totals.output, 35, "request-local output is summed once");
    assert_eq!(totals.cache.logical_input_tokens, 300);
    let requests = &totals.cache.requests;
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].request.ordinal, 1);
    assert_eq!(requests[0].request.input, 100);
    assert_eq!(requests[1].request.ordinal, 2);
    assert_eq!(requests[1].request.input, 200);
    assert_eq!(requests[2].request.ordinal, 3);
    assert_eq!(requests[2].request.input, 50);
    assert_eq!(requests[2].request.normalized, None);
}

fn metrics_usage(logical: u64, output: u64, model: &str, request_kind: UsageRequestKind) -> Usage {
    Usage {
        input: logical,
        output,
        reasoning: 0,
        cached: 0,
        source: UsageSource::ProviderReported,
        account: Some(CredentialAlias::new("billing-key")),
        accounts: Vec::new(),
        normalized: Some(NormalizedUsage {
            logical_input: logical,
            uncached_input: logical,
            billed_output: output,
            cache_status: CacheStatAvailability::Present,
            cache_telemetry_input: logical,
            ..NormalizedUsage::default()
        }),
        scope: Some(UsageScope {
            provider: "openai".into(),
            model: model.into(),
            account_scope: Some(CredentialAlias::new("billing-key")),
            auth_scope: "api_key".into(),
            api_family: None,
            effort: None,
            speed: None,
            cache_epoch: "metrics-epoch".into(),
            stable_prefix_tokens: 0,
            cache_boundaries: None,
            request_kind,
            run: Some(RunId::new("metrics-run")),
            agent: None,
            prefix_digests: None,
        }),
        cache_cost: None,
        request: None,
    }
}

fn cache_reread_metrics_usage(run: &str, logical: u64, output: u64, cache_read: u64) -> Usage {
    let mut usage = metrics_usage(logical, output, "gpt-5.2", UsageRequestKind::MainTurn);
    usage.cached = cache_read;
    let normalized = usage.normalized.as_mut().expect("normalized usage");
    normalized.uncached_input = logical.saturating_sub(cache_read);
    normalized.cache_read_input = cache_read;
    usage.scope.as_mut().expect("usage scope").run = Some(RunId::new(run));
    usage
}

fn cache_reread_metric_snapshot(calls: &[(&str, u64, u64, u64)]) -> AgentUsageMetrics {
    let mut folder = SessionFolder::new("gpt-5.2");
    for (index, &(run, logical, output, cache_read)) in calls.iter().enumerate() {
        let seq = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
        folder.push(&envelope(
            seq,
            Some(run),
            Some("agent-cache"),
            seq,
            usage_payload(cache_reread_metrics_usage(run, logical, output, cache_read)),
        ));
    }
    folder
        .agent_snapshot(
            &SessionId::new("s-usage"),
            Some(&AgentId::new("agent-cache")),
            u64::try_from(calls.len()).unwrap_or(u64::MAX),
        )
        .and_then(|snapshot| snapshot.usage)
        .expect("cache re-read usage")
}

fn cancelled_cache_reread_metric_snapshot(requests: &[(u64, u64, u64)]) -> AgentUsageMetrics {
    let mut folder = SessionFolder::new("gpt-5.2");
    let mut cumulative_logical = 0_u64;
    let mut cumulative_output = 0_u64;
    let mut cumulative_cache_read = 0_u64;
    for (index, &(logical, output, cache_read)) in requests.iter().enumerate() {
        let ordinal = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
        let mut usage =
            cache_reread_metrics_usage("run-cancelled-cache", logical, output, cache_read);
        usage.request = Some(RequestUsage {
            ordinal,
            input: usage.input,
            output: usage.output,
            reasoning: None,
            cached: Some(usage.cached),
            source: usage.source,
            account: usage.account.clone(),
            normalized: usage.normalized.clone(),
            cache_cost: usage.cache_cost,
            cache: None,
            orchestration: None,
        });

        // The actor journals a cumulative turn snapshot while `request`
        // retains this response's local counters. Reproduce that exact shape:
        // the folder must split completed requests before a later cancellation.
        cumulative_logical = cumulative_logical.saturating_add(logical);
        cumulative_output = cumulative_output.saturating_add(output);
        cumulative_cache_read = cumulative_cache_read.saturating_add(cache_read);
        usage.input = cumulative_logical;
        usage.output = cumulative_output;
        usage.cached = cumulative_cache_read;
        usage.normalized = Some(NormalizedUsage {
            logical_input: cumulative_logical,
            uncached_input: cumulative_logical.saturating_sub(cumulative_cache_read),
            billed_output: cumulative_output,
            cache_read_input: cumulative_cache_read,
            cache_status: CacheStatAvailability::Present,
            cache_telemetry_input: cumulative_logical,
            ..NormalizedUsage::default()
        });
        folder.push(&envelope(
            ordinal,
            Some("run-cancelled-cache"),
            Some("agent-cache"),
            ordinal,
            usage_payload(usage),
        ));
    }
    let terminal_seq = u64::try_from(requests.len())
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    folder.push(&envelope(
        terminal_seq,
        Some("run-cancelled-cache"),
        None,
        terminal_seq,
        serde_json::to_value(EventPayload::RunState(
            haider_protocol::state::RunState::Cancelled,
        ))
        .expect("cancelled state"),
    ));
    let snapshot = folder
        .agent_snapshot(
            &SessionId::new("s-usage"),
            Some(&AgentId::new("agent-cache")),
            terminal_seq,
        )
        .expect("cancelled cache snapshot");
    assert!(!snapshot.live);
    snapshot.usage.expect("cancelled cache usage")
}

/// MUTATION CHECK: replace `logical.min(accumulator.prev_prefix_tokens)` with
/// `logical`; the genuinely single completed request reports `Some(0)` instead
/// of the required absence.
#[test]
fn cache_reread_metric_single_completed_request_then_cancelled_is_none() {
    let usage = cancelled_cache_reread_metric_snapshot(&[(1_000, 100, 0)]);
    assert_eq!(usage.cache_reread_hit_basis_points, None);
}

/// MUTATION CHECK: remove `request_ordinal` from `UsageChunkKey`; the two
/// request-local rows collapse back to one lane snapshot and the metric becomes
/// `None` after cancellation.
#[test]
fn cache_reread_metric_two_completed_requests_then_cancelled_is_present() {
    let usage = cancelled_cache_reread_metric_snapshot(&[(1_000, 100, 0), (1_100, 100, 900)]);
    assert_eq!(usage.cache_reread_hit_basis_points, Some(8_181));
}

/// MUTATION CHECK: remove `chronological_chunks.sort_by_key`; key-order folding drops the expected 10_000 to 5_000.
#[test]
fn cache_reread_metric_steady_state_excludes_unavoidable_first_input() {
    let usage = cache_reread_metric_snapshot(&[
        ("run-z-first", 1_000, 0, 0),
        ("run-a-second", 1_000, 0, 1_000),
        ("run-m-third", 1_000, 0, 1_000),
    ]);
    assert_eq!(usage.cache_reread_hit_basis_points, Some(10_000));
    assert_eq!(usage.cache_hit_basis_points, Some(6_666));
}

/// MUTATION CHECK: replace `logical.min(accumulator.prev_prefix_tokens)` with `accumulator.prev_prefix_tokens`; compaction returns 4_654 instead of 10_000.
#[test]
fn cache_reread_metric_compaction_clamps_cacheable_window() {
    let usage = cache_reread_metric_snapshot(&[
        ("run-first", 1_000, 100, 0),
        ("run-compacted", 400, 50, 512),
    ]);
    assert_eq!(usage.cache_reread_hit_basis_points, Some(10_000));
}

/// MUTATION CHECK: replace `read.min(cacheable)` with `cacheable`; real eviction reports 10_000 instead of 6_278.
#[test]
fn cache_reread_metric_real_eviction_drives_ratio_down() {
    let usage = cache_reread_metric_snapshot(&[
        ("run-first", 10_000, 1_000, 0),
        ("run-steady", 11_000, 1_000, 11_000),
        ("run-evicted", 11_819, 1_000, 3_328),
    ]);
    assert_eq!(usage.cache_reread_hit_basis_points, Some(6_278));
    assert!(usage.cache_reread_hit_basis_points < Some(7_000));
}

/// LAW mv1 — Started+Completed for one durable ToolCall is one attempt;
/// Delta and CommandExecution never count, while a Completed-only replay is
/// the one allowed fallback.
///
/// MUTATION CHECK (executed): salt the uniqueness key with envelope sequence;
/// Started+Completed for one item became two attempts (expected 2, got 3).
#[test]
fn mv1_tool_count_uniqueness_started_completed_delta_and_command() {
    use haider_protocol::ids::ItemId;
    use haider_protocol::item::{ItemDelta, ItemEvent, ToolStatus, TurnItem};

    let tool = |status| TurnItem::ToolCall {
        call_id: "call-1".into(),
        name: "fs_read".into(),
        args: serde_json::json!({}),
        status,
        activity: None,
    };
    let command = TurnItem::CommandExecution {
        call_id: "cmd-1".into(),
        command: "pwd".into(),
        status: ToolStatus::InProgress,
        exit_code: None,
    };
    let events = [
        ItemEvent::Started {
            item_id: ItemId::new("tool-1"),
            item: tool(ToolStatus::InProgress),
        },
        ItemEvent::Delta {
            item_id: ItemId::new("tool-1"),
            delta: ItemDelta::ToolArgs {
                fragment: "{}".into(),
            },
        },
        ItemEvent::Completed {
            item_id: ItemId::new("tool-1"),
            item: tool(ToolStatus::Completed),
        },
        ItemEvent::Started {
            item_id: ItemId::new("cmd-1"),
            item: command.clone(),
        },
        ItemEvent::Completed {
            item_id: ItemId::new("cmd-1"),
            item: command,
        },
        ItemEvent::Completed {
            item_id: ItemId::new("tool-2"),
            item: tool(ToolStatus::Failed),
        },
    ];
    let mut folder = SessionFolder::new("gpt-5.2");
    for (index, event) in events.into_iter().enumerate() {
        folder.push(&envelope(
            index as u64 + 1,
            Some("metrics-run"),
            Some("agent-a"),
            index as u64 + 1,
            serde_json::to_value(EventPayload::Item(event)).expect("item"),
        ));
    }
    let snapshot = folder
        .agent_snapshot(
            &SessionId::new("s-usage"),
            Some(&AgentId::new("agent-a")),
            6,
        )
        .expect("snapshot");
    assert_eq!(snapshot.tool_attempts, 2);
}

/// LAW mv2 — later cumulative usage replaces the same full lane key, while a
/// distinct request lane remains additive.
///
/// MUTATION CHECK (executed): sum both same-key snapshots; 250 became 350.
#[test]
fn mv2_latest_snapshot_replaces_same_key_and_distinct_keys_sum() {
    let mut folder = SessionFolder::new("gpt-5.2");
    for (seq, logical, lane) in [
        (1, 100, UsageRequestKind::MainTurn),
        (2, 200, UsageRequestKind::MainTurn),
        (3, 50, UsageRequestKind::Compaction),
    ] {
        folder.push(&envelope(
            seq,
            Some("metrics-run"),
            Some("agent-a"),
            seq,
            usage_payload(metrics_usage(logical, 10, "gpt-5.2", lane)),
        ));
    }
    let usage = folder
        .agent_snapshot(
            &SessionId::new("s-usage"),
            Some(&AgentId::new("agent-a")),
            3,
        )
        .and_then(|snapshot| snapshot.usage)
        .expect("usage");
    assert_eq!(usage.logical_input_tokens, 250);
    assert_eq!(usage.billed_output_tokens, 20);
    assert_eq!(usage.breakdowns.len(), 2);
}

/// LAW mv3 — agent identity remains queryable after the latest-snapshot fold,
/// while the pre-existing account report still receives the exact combined
/// totals.
///
/// MUTATION CHECK (executed): erase the agent key; one agent snapshot absorbed
/// the other and this separate-query assertion failed.
#[test]
fn mv3_agent_dimension_preserved_and_account_report_unchanged() {
    let mut folder = SessionFolder::new("gpt-5.2");
    for (seq, agent, logical) in [(1, "agent-a", 100), (2, "agent-b", 200)] {
        let mut usage = metrics_usage(logical, 10, "gpt-5.2", UsageRequestKind::MainTurn);
        usage.cached = logical / 2;
        let normalized = usage.normalized.as_mut().expect("normalized");
        normalized.uncached_input = logical - usage.cached;
        normalized.cache_read_input = usage.cached;
        folder.push(&envelope(
            seq,
            Some("metrics-run"),
            Some(agent),
            seq,
            usage_payload(usage),
        ));
    }
    for (agent, expected) in [("agent-a", 100), ("agent-b", 200)] {
        let usage = folder
            .agent_snapshot(&SessionId::new("s-usage"), Some(&AgentId::new(agent)), 2)
            .and_then(|snapshot| snapshot.usage)
            .expect("agent usage");
        assert_eq!(usage.logical_input_tokens, expected);
    }
    let stats = folder.finish();
    assert_eq!(
        stats.tokens[&CredentialAlias::new("billing-key")].input,
        300,
        "account aggregation remains the unchanged sum of both agents"
    );
    let account = &stats.tokens[&CredentialAlias::new("billing-key")];
    assert_eq!(account.output, 20);
    assert_eq!(account.cached, 150);
    assert_eq!(account.cache.logical_input_tokens, 300);
    assert_eq!(account.cache.uncached_input_tokens, 150);
    assert_eq!(account.cache.cache_read_tokens, 150);
    assert!(account.est_cost_usd.is_some_and(|cost| cost > 0.0));
    assert_eq!(account.api_equivalent_est_cost_usd, account.est_cost_usd);

    // A root session remains the `None` bucket after a child transcript
    // projection arrives carrying the child's agent id on the parent run.
    let mut root = SessionFolder::new("gpt-5.2");
    root.push(&envelope(
        1,
        Some("root-run"),
        None,
        1,
        usage_payload(metrics_usage(75, 5, "gpt-5.2", UsageRequestKind::MainTurn)),
    ));
    root.push(&envelope(
        2,
        Some("root-run"),
        Some("agent-child"),
        2,
        serde_json::to_value(EventPayload::UserMessage {
            text: "mirrored child prompt".into(),
            attachments: Vec::new(),
            mode: haider_protocol::DeliveryMode::Steer,
        })
        .expect("prompt"),
    ));
    let root_snapshot = root
        .primary_agent_snapshot(&SessionId::new("root-session"), 2)
        .expect("root metrics");
    assert_eq!(root_snapshot.agent, None);
    assert_eq!(
        root_snapshot
            .usage
            .expect("root usage")
            .logical_input_tokens,
        75
    );

    // Child sessions begin with an unscoped SessionCreated row; roster
    // snapshots must still select the first actual delegated agent.
    let mut child = SessionFolder::new("gpt-5.2");
    child.push(&envelope(
        1,
        None,
        None,
        1,
        serde_json::to_value(EventPayload::RunState(
            haider_protocol::state::RunState::Thinking,
        ))
        .expect("state"),
    ));
    child.push(&envelope(
        2,
        Some("metrics-run"),
        Some("agent-a"),
        2,
        usage_payload(metrics_usage(
            100,
            10,
            "gpt-5.2",
            UsageRequestKind::DelegatedAgent,
        )),
    ));
    assert_eq!(
        child
            .primary_agent_snapshot(&SessionId::new("child-session"), 2)
            .and_then(|snapshot| snapshot.agent),
        Some(AgentId::new("agent-a"))
    );
}

/// LAW mv4 — no usage fact remains `None`; one unknown-priced lane poisons
/// the complete aggregate instead of becoming a partial or `$0` estimate.
///
/// MUTATION CHECK (executed): omit the unpriced lane's
/// `all_lanes_priced = false`; the aggregate exposed a known partial.
#[test]
fn mv4_no_usage_is_none_and_unknown_or_mixed_price_is_unpriced() {
    let mut empty = SessionFolder::new("gpt-5.2");
    empty.push(&envelope(
        1,
        Some("metrics-run"),
        Some("agent-a"),
        1,
        serde_json::to_value(EventPayload::RunState(
            haider_protocol::state::RunState::Thinking,
        ))
        .expect("state"),
    ));
    assert!(
        empty
            .agent_snapshot(
                &SessionId::new("s-usage"),
                Some(&AgentId::new("agent-a")),
                1,
            )
            .expect("snapshot")
            .usage
            .is_none()
    );

    let mut mixed = SessionFolder::new("gpt-5.2");
    for (seq, model, lane) in [
        (1, "gpt-5.2", UsageRequestKind::MainTurn),
        (2, "unknown-model", UsageRequestKind::Compaction),
    ] {
        mixed.push(&envelope(
            seq,
            Some("metrics-run"),
            Some("agent-a"),
            seq,
            usage_payload(metrics_usage(100, 10, model, lane)),
        ));
    }
    let usage = mixed
        .agent_snapshot(
            &SessionId::new("s-usage"),
            Some(&AgentId::new("agent-a")),
            2,
        )
        .and_then(|snapshot| snapshot.usage)
        .expect("usage");
    assert!(!usage.all_lanes_priced);
    assert_eq!(usage.metered_cost_microusd, None);
    assert_eq!(usage.api_equivalent_cost_microusd, None);
}

/// Q4 law: a scoped custom provider cannot inherit built-in pricing from a
/// colliding model slug, including a stale model-only cache estimate already
/// persisted by an older writer.
///
/// MUTATION CHECK: use the compatibility model-only estimators for scoped
/// rows, or trust `Usage.cache_cost` before qualifying its provider; one of
/// the cost assertions becomes present.
#[test]
fn custom_provider_model_collision_remains_unpriced_in_live_and_account_folds() {
    let mut usage = metrics_usage(1_000_000, 100_000, "gpt-5", UsageRequestKind::MainTurn);
    usage.cached = 800_000;
    let normalized = usage.normalized.as_mut().expect("normalized usage");
    normalized.uncached_input = 200_000;
    normalized.cache_read_input = 800_000;
    usage.scope.as_mut().expect("usage scope").provider = "router-lab".into();
    usage.cache_cost = Some(CacheCostEstimate {
        input_with_cache_usd: 0.1,
        input_without_cache_usd: 1.0,
        estimated_savings_usd: 0.9,
        explicit_storage_usd: 0.0,
    });

    let mut folder = SessionFolder::new("gpt-5");
    folder.push(&envelope(
        1,
        Some("metrics-run"),
        Some("agent-a"),
        1,
        usage_payload(usage),
    ));
    let live = folder
        .agent_snapshot(
            &SessionId::new("s-custom-price"),
            Some(&AgentId::new("agent-a")),
            1,
        )
        .and_then(|snapshot| snapshot.usage)
        .expect("live custom usage");
    assert!(!live.all_lanes_priced);
    assert_eq!(live.metered_cost_microusd, None);
    assert_eq!(live.api_equivalent_cost_microusd, None);

    let stats = folder.finish();
    let account = &stats.tokens[&CredentialAlias::new("billing-key")];
    assert_eq!(account.est_cost_usd, None);
    assert_eq!(account.api_equivalent_est_cost_usd, None);
    assert_eq!(account.cache.input_with_cache_usd, None);
    assert_eq!(account.cache.api_equivalent_input_with_cache_usd, None);
}

/// LAW mv6 — a terminal committed state forces a settled snapshot through
/// that exact sequence, while Error/Cancelled retain partial work.
///
/// MUTATION CHECK (executed): clear usage chunks on terminal; both terminal
/// cases lost their 110 normalized tokens and the assertions failed.
#[test]
fn mv6_terminal_snapshot_drops_live_and_retains_error_cancel_partials() {
    for terminal in [
        haider_protocol::state::RunState::Errored,
        haider_protocol::state::RunState::Cancelled,
    ] {
        let mut folder = SessionFolder::new("gpt-5.2");
        folder.push(&envelope(
            1,
            Some("metrics-run"),
            Some("agent-a"),
            100,
            usage_payload(metrics_usage(
                100,
                10,
                "gpt-5.2",
                UsageRequestKind::MainTurn,
            )),
        ));
        folder.push(&envelope(
            2,
            Some("metrics-run"),
            None,
            700,
            serde_json::to_value(EventPayload::RunState(terminal)).expect("terminal"),
        ));
        let snapshot = folder
            .agent_snapshot(
                &SessionId::new("s-usage"),
                Some(&AgentId::new("agent-a")),
                2,
            )
            .expect("snapshot");
        assert!(!snapshot.live);
        assert_eq!(snapshot.terminal_at_ms, Some(700));
        let usage = snapshot.usage.expect("partials retained");
        assert_eq!(
            usage
                .logical_input_tokens
                .saturating_add(usage.billed_output_tokens),
            110
        );
    }
}

#[test]
fn provider_operation_reservation_does_not_create_agent_metrics() {
    let mut folder = SessionFolder::new("gpt-5.2");
    folder.push(&envelope(
        1,
        Some("loom-authoring"),
        None,
        100,
        haider_protocol::cache::ProviderOperationEventPayload::ProviderOperationReserved {
            request_kind: haider_protocol::cache::ProviderRequestKind::Side,
        }
        .to_payload_value()
        .expect("provider operation reservation"),
    ));

    assert!(
        folder
            .primary_agent_snapshot(&SessionId::new("s-usage"), 1)
            .is_none(),
        "a Loom/provider-support ordinal reservation is not root-agent work"
    );
    assert!(folder.run_agents.is_empty());
    assert!(folder.timings.is_empty());
}

/// LAW (meter_routing_is_flavor_and_provider_strict): only the three OAuth
/// subscriptions with supported server meters route to one; Grok's quota
/// lane, the SAME provider names under an API key, and unknown providers are
/// meterless.
#[test]
fn meter_routing_is_flavor_and_provider_strict() {
    use haider_provider::UsageMeterEndpoint;
    let cases = [
        ("openai-oauth", Some(UsageMeterEndpoint::OpenAiOauth)),
        ("anthropic-oauth", Some(UsageMeterEndpoint::AnthropicOauth)),
        ("kimi-oauth", Some(UsageMeterEndpoint::KimiOauth)),
        // Owner ask (plan-usage UI): the Grok proxy's billing surface IS the
        // subscription meter — weekly credit percent, on-demand pool, plan
        // tier — so grok-oauth routes to the fourth meter like the other
        // CLI lanes. Local usage stays zero-cost under subscription pricing.
        ("grok-oauth", Some(UsageMeterEndpoint::GrokOauth)),
        ("openai", None),
        ("anthropic", None),
        ("gemini", None),
        ("deepseek", None),
        ("xai", None),
        ("opencode-zen", None),
    ];
    for (provider, expected) in cases {
        assert_eq!(
            meter_for(&descriptor(provider, "a", AuthMethod::OAuth)),
            expected,
            "oauth {provider}"
        );
        assert_eq!(
            meter_for(&descriptor(provider, "a", AuthMethod::ApiKey)),
            None,
            "api-key {provider} must never meter"
        );
    }
}

/// LAW (970 layer B): a LINKED Grok CLI row carries no stored tier — the
/// Grok store has no such field and the access token is never decoded for
/// one. The tier reaches the report through the existing live `grok-oauth`
/// meter, with no code path specific to linked rows.
///
/// MUTATION CHECK: stop overwriting `plan` from the meter reading, or route
/// a linked `grok-oauth` descriptor away from `UsageMeterEndpoint::GrokOauth`.
/// Expected runtime failure: `SuperGrok` never arrives and the weekly window
/// disappears.
#[tokio::test]
async fn linked_grok_source_row_reports_its_tier_from_the_live_meter() {
    use haider_provider::UsageMeterEndpoint;
    let body = br#"{
        "subscriptionTier": "SuperGrok",
        "config": {
            "creditUsagePercent": 42.5,
            "currentPeriod": {
                "type": "USAGE_PERIOD_TYPE_WEEKLY",
                "start": "2026-07-03T04:01:09.238389+00:00",
                "end": "2026-07-10T04:01:09.238389+00:00"
            }
        }
    }"#
    .to_vec();
    let http = Arc::new(StubHttp::new([(
        UsageMeterEndpoint::GrokOauth.url().to_owned(),
        (200, body),
    )]));

    // Exactly the descriptor source reconciliation writes for a linked
    // `~/.grok` root: OAuth, `grok-oauth`, an email identity, and NO plan.
    let mut linked = descriptor("grok-oauth", "grok-2f8c1d0a4b6e", AuthMethod::OAuth);
    linked.identity = "pilot@example.test".into();
    linked.account_identity = Some(AccountIdentity {
        subject_hash: None,
        email: Some("pilot@example.test".into()),
        display_name: None,
        account_id: Some("xai:user-linked".into()),
        plan: None,
        issuer: Some("https://auth.x.ai".into()),
        captured_at: 1,
        verified: false,
    });
    assert_eq!(meter_for(&linked), Some(UsageMeterEndpoint::GrokOauth));

    let service = service_with_clock(
        vec![linked],
        Some(Arc::new(StubTokens {
            bytes: b"linked-access-token".to_vec(),
        })),
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        Arc::new(AtomicU64::new(1_777_075_200_000)),
    );
    let (_root, store) = empty_store().await;
    let report = service.report(&store).await.expect("report");

    assert_eq!(report.accounts.len(), 1);
    assert_eq!(
        report.accounts[0].plan.as_deref(),
        Some("SuperGrok"),
        "the tier renders from the meter reading, never from the store"
    );
    let AccountMeterStateV1::Metered { windows } = &report.accounts[0].meter else {
        panic!("a linked Grok row is metered like any other grok-oauth account");
    };
    assert_eq!(windows[0].window, "weekly");
    assert_eq!(http.calls(), 1);
    assert_eq!(
        http.requests()[0].0,
        UsageMeterEndpoint::GrokOauth.url(),
        "no linked-row-specific endpoint exists"
    );
}

// ---------------------------------------------------------------------------
// v0.0.970: honest absence for the supervised Antigravity agent
// ---------------------------------------------------------------------------

/// Antigravity exposes NO structured quota over ACP (verified twice against
/// the published v1 schema and the live 1.1.1 binary), so the account reports
/// typed unavailability — never zero usage, never a synthesized reset, and
/// never a probe to an endpoint that does not exist.
///
/// MUTATION CHECK: answer `AccountMeterStateV1::LocalOnly` for this provider.
/// Expected runtime failure: the state assertion below, because `LocalOnly`
/// asserts Haider's own counters are the truth for an agent that reports no
/// tokens at all — which renders as zero usage.
#[tokio::test]
async fn a_supervised_agent_account_reports_unavailable_not_zero_usage() {
    let http = Arc::new(StubHttp::new([]));
    let service = service_with_clock(
        vec![descriptor(
            "google-antigravity",
            "google-work",
            AuthMethod::OAuth,
        )],
        None,
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        Arc::new(AtomicU64::new(1_000_000)),
    );
    let (_root, store) = empty_store().await;
    let report = service.report(&store).await.expect("report");

    let account = &report.accounts[0];
    assert_eq!(
        account.meter,
        AccountMeterStateV1::Unavailable {
            reason: "provider_exposes_no_quota".into(),
            retry_at_ms: None,
        }
    );
    assert!(
        !matches!(account.meter, AccountMeterStateV1::Metered { .. }),
        "absent data is never rendered as a metered window"
    );
    assert_eq!(
        account.plan, None,
        "no plan is claimed: the agent never reports one, and a model in the \
         catalog is not evidence of Pro or Ultra"
    );
    assert_eq!(
        http.calls(),
        0,
        "there is no quota endpoint to probe, so none is probed"
    );
    // The local fold contributes nothing, which is exactly why `LocalOnly`
    // would have been a lie here.
    assert_eq!(account.local.input_tokens, 0);
    assert_eq!(account.local.output_tokens, 0);

    // `meter_for` still declines the account: no HTTP meter exists for it.
    assert!(
        meter_for(&descriptor(
            "google-antigravity",
            "google-work",
            AuthMethod::OAuth
        ))
        .is_none()
    );
}

/// A provider-supplied retry instant IS published, exactly as given, and
/// nothing else ever becomes a timestamp.
///
/// MUTATION CHECK: derive `resets_at_ms` from Google's documented five-hour
/// cadence (`now + 5h`) instead of the descriptor's instant. Expected runtime
/// failure: the exact-instant assertion, since the clock is 1_000_000 and the
/// published window would move.
#[tokio::test]
async fn only_a_provider_supplied_retry_instant_becomes_a_published_window() {
    let mut limited = descriptor("google-antigravity", "google-limited", AuthMethod::OAuth);
    // A provider-supplied instant that is NOT any multiple of five hours or a
    // week from the clock, so no cadence arithmetic could have produced it.
    limited.status = CredentialStatus::Limited {
        until_ms: 1_763_500_123_456,
        window: None,
        reset_unknown: false,
        additional_windows: Vec::new(),
    };
    let http = Arc::new(StubHttp::new([]));
    let service = service_with_clock(
        vec![limited],
        None,
        Arc::clone(&http) as Arc<dyn UsageMeterHttp>,
        Arc::new(AtomicU64::new(1_000_000)),
    );
    let (_root, store) = empty_store().await;
    let report = service.report(&store).await.expect("report");

    let AccountMeterStateV1::Metered { windows } = &report.accounts[0].meter else {
        panic!("a provider-supplied retry instant is publishable");
    };
    assert_eq!(
        windows.len(),
        1,
        "exactly the one window the provider named"
    );
    assert_eq!(windows[0].window, "retry_after");
    assert!(
        (windows[0].utilization - 1.0).abs() < f64::EPSILON,
        "a rate-limited account is fully consumed, which is what the upstream \
         error said"
    );
    assert_eq!(windows[0].resets_at_ms, Some(1_763_500_123_456));
    assert_eq!(windows[0].label, None);
    assert_eq!(report.accounts[0].plan, None);
    assert_eq!(http.calls(), 0);
}

/// Every durable credential failure keeps its OWN typed reason rather than
/// collapsing into the no-quota reason: a revoked Google login is a different,
/// more actionable state than "this protocol publishes no quota".
///
/// MUTATION CHECK: return the no-quota reason unconditionally from
/// `agent_owned_meter_state`. Expected runtime failure: each of the four
/// typed-reason assertions below.
#[test]
fn a_supervised_agent_keeps_the_typed_credential_reasons() {
    use super::{ACP_AGENT_NO_QUOTA_REASON, agent_owned_meter, agent_owned_meter_state};

    for (status, expected) in [
        (CredentialStatus::Ok, ACP_AGENT_NO_QUOTA_REASON),
        (CredentialStatus::Expired, "credential_expired"),
        (CredentialStatus::Revoked, "credential_revoked"),
        (
            CredentialStatus::NeedsAttention {
                reason: CredentialAttentionReason::SourceGone,
            },
            "credential_source_gone",
        ),
    ] {
        assert_eq!(
            agent_owned_meter_state(&status),
            AccountMeterStateV1::Unavailable {
                reason: expected.into(),
                retry_at_ms: None,
            },
            "{status:?}"
        );
    }

    // The lane is scoped to the supervised agent's OAuth accounts only.
    assert!(agent_owned_meter(&descriptor(
        "google-antigravity",
        "google-work",
        AuthMethod::OAuth
    )));
    assert!(!agent_owned_meter(&descriptor(
        "gemini",
        "gemini-key",
        AuthMethod::ApiKey
    )));
    assert!(!agent_owned_meter(&descriptor(
        "google-antigravity",
        "impossible",
        AuthMethod::ApiKey
    )));
}

#[test]
fn orchestration_usage_reconciles_source_attempts_wall_and_unique_cas() {
    let mut folder = SessionFolder::new("gpt-5.2");
    let mut usage = plain_usage(100, 20, "billing-key");
    usage.request = Some(RequestUsage {
        ordinal: 1,
        input: 100,
        output: 20,
        reasoning: None,
        cached: None,
        source: UsageSource::ProviderReported,
        account: Some(CredentialAlias::new("billing-key")),
        normalized: None,
        cache_cost: None,
        cache: None,
        orchestration: Some(OrchestrationRequestAttributionV1 {
            transport: "instruct-pipe-dag-v1".into(),
            generated_source_bytes: 200,
            generated_source_tokens: 50,
            token_basis: "estimated_utf8_bytes_div_4".into(),
            tokenizer_id: None,
            generating_request_ordinal: 1,
            graph_mode: OrchestrationGraphModeV1::Inline,
            cold_schema_discovery: false,
        }),
    });
    folder.push(&envelope(
        1,
        Some("orch-run"),
        None,
        1_000,
        usage_payload(usage),
    ));

    let shared = InstructEvidenceRef::new(
        ArtifactRef::new(format!("blake3:{}", "a".repeat(64))),
        "OrchCheckpointV1",
        10,
        vec![],
    );
    let receipt = InstructEvidenceRef::new(
        ArtifactRef::new(format!("blake3:{}", "b".repeat(64))),
        "OrchResultV1",
        20,
        vec![],
    );
    let terminal = ScriptTerminalV1 {
        version: 1,
        script_id: "script-usage".into(),
        status: ScriptTerminalStatusV1::Completed,
        request_digest: format!("blake3:{}", "c".repeat(64)),
        shape_digest: Some(format!("blake3:{}", "d".repeat(64))),
        source_digest: Some(format!("blake3:{}", "e".repeat(64))),
        final_checkpoint: Some(shared.clone()),
        terminal_ref: Some(shared),
        selected_exit: Some(9),
        value: None,
        reason_code: Some("exit".into()),
        reason: None,
        counts: ScriptCountsV1 {
            calls: 2,
            attempts: 3,
            completed: 2,
            failed: 1,
            ..ScriptCountsV1::default()
        },
        admission_us: 250,
        scheduling_us: 750,
        screenshot_count: 2,
        screenshot_bytes: 30,
        receipt_refs: vec![receipt],
        started_at_ms: 1_000,
        finished_at_ms: 1_125,
    };
    folder.push(&envelope(
        2,
        Some("orch-run"),
        None,
        1_125,
        serde_json::to_value(EventPayload::Item(
            haider_protocol::item::ItemEvent::Completed {
                item_id: haider_protocol::ids::ItemId::new("orch-terminal"),
                item: haider_protocol::item::TurnItem::Extension {
                    kind: haider_protocol::orchestration::ORCHESTRATION_TERMINAL_EXTENSION.into(),
                    data: serde_json::to_value(terminal).expect("terminal payload"),
                },
            },
        ))
        .expect("item payload"),
    ));

    let mut totals = HashMap::new();
    attribute_session(&mut totals, 1_000, folder.finish());
    let orchestration = &totals[&CredentialAlias::new("billing-key")].orchestration;
    assert_eq!(orchestration.scripts, 1);
    assert_eq!(orchestration.generated_source_bytes, 200);
    assert_eq!(orchestration.generated_source_tokens, 50);
    assert_eq!(orchestration.child_attempts, 3);
    assert_eq!(orchestration.retries, 1);
    assert_eq!(orchestration.wall_ms, 125);
    assert_eq!(orchestration.admission_us, 250);
    assert_eq!(orchestration.scheduling_us, 750);
    assert_eq!(orchestration.canonical_bytes, 40);
    assert_eq!(orchestration.unique_cas_bytes, 30);
    assert_eq!(orchestration.screenshot_count, 2);
    assert_eq!(orchestration.screenshot_bytes, 30);
}

async fn origin_session(store: &haider_core::SqliteStoreHandle, id: &str, autonomous: bool) {
    use haider_protocol::session::SessionInteractionModeV1;
    store
        .create_session_with_interaction_mode(
            haider_core::SessionCreateCommand {
                resolved_model: None,
                command_id: format!("create-{id}"),
                request_digest: format!("digest-{id}"),
                request_json: serde_json::json!({"session":id}).to_string(),
                session_id: SessionId::new(id),
                cwd: std::env::current_dir()
                    .expect("cwd")
                    .to_string_lossy()
                    .into_owned(),
                provider: "fake".into(),
                model: "alpha".into(),
                model_catalog_key: None,
                max_tokens: 4096,
                max_tokens_source: None,
                permission_overrides: None,
                effort: None,
                fast: false,
                cache_policy: Default::default(),
                system_prompt_version: "test-v1".into(),
                event_id: EventId::new(format!("created-{id}")),
                device_id: DeviceId::new("test"),
            },
            if autonomous {
                SessionInteractionModeV1::Autonomous
            } else {
                SessionInteractionModeV1::Interactive
            },
        )
        .await
        .expect("create");
}

async fn origin_delegation(store: &haider_core::SqliteStoreHandle, depth: u32) {
    use haider_protocol::agent::{AgentManifest, AgentRole, Grant, Placement};
    use haider_protocol::ids::{ItemId, LeaseId};
    let parent = depth - 1;
    let agent = AgentId::new(format!("agent-{depth}"));
    let parent_agent = (parent > 0).then(|| AgentId::new(format!("agent-{parent}")));
    store
        .create_delegation(haider_core::DelegationRecord {
            agent_id: agent.clone(),
            child_session_id: SessionId::new(format!("s{depth}")),
            child_run_id: RunId::new(format!("r{depth}")),
            parent_session_id: SessionId::new(format!("s{parent}")),
            parent_run_id: RunId::new(format!("r{parent}")),
            parent_branch_id: None,
            call_id: format!("spawn-{depth}"),
            tool_item_id: ItemId::new(format!("spawn-item-{depth}")),
            parent_agent_id: parent_agent.clone(),
            root_session_id: SessionId::new("s0"),
            depth,
            task: "verify".into(),
            prompt: "fixture".into(),
            manifest: AgentManifest {
                agent: agent.clone(),
                role: AgentRole::Subagent,
                task: "verify".into(),
                callsign: None,
                model_profile: "alpha".into(),
                grant: Grant {
                    tools: vec![],
                    effect_ceiling: vec![],
                },
                budget_tokens: None,
                placement: Placement::Local,
                lease: LeaseId::new(format!("lease-{depth}")),
                fencing_epoch: store.worker_generation(),
                attempt: 0,
                parent: parent_agent,
                coordinates: None,
                cli_scope: None,
            },
            state: haider_core::DelegationState::Spawned,
            report: None,
        })
        .await
        .expect("delegate");
    store.mark_delegation_running(agent).await.expect("running");
}

async fn commit_origins(
    store: &haider_core::SqliteStoreHandle,
    id: &str,
    mut batch: super::usage_attribution_tests::Journal,
) -> Vec<RawEnvelope> {
    use haider_core::StoreHandle;
    for event in &mut batch.0 {
        event.session_id = SessionId::new(id);
        event.event_id = EventId::new(format!("{id}-{}-{}", store.worker_generation(), event.seq));
        event.seq = 0;
        event.worker_generation = store.worker_generation();
        event.authority_epoch = 0;
        event.committed_at_ms = 0;
    }
    store.append(&mut batch.0).await.expect("append");
    batch.0
}

async fn origin_journals(store: &haider_core::SqliteStoreHandle) -> Vec<RawEnvelope> {
    use haider_core::StoreHandle;
    let mut events = vec![];
    let mut sessions = store.session_ids().await.expect("sessions");
    sessions.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    for session in sessions {
        events.extend(store.read(&session, 0, 512).await.expect("journal"));
    }
    events
}

#[tokio::test]
async fn usage_attribution_tests_sqlite_report_reopens_across_pages_and_preserves_history() {
    use super::usage_attribution_tests::{Journal, usage};
    use haider_protocol::ids::NodeId;
    use haider_protocol::usage::{UsageOriginV1 as Origin, UsageReportV1};
    use serde_json::{Value, json};

    let (root, store) = empty_store().await;
    origin_session(&store, "s0", false).await;
    for depth in 1..=3 {
        origin_session(&store, &format!("s{depth}"), false).await;
        origin_delegation(&store, depth).await;
    }
    let mut prefix = Journal::default();
    prefix.push("r0", json!({"type":"run_state","state":"queued"}));
    while prefix.0.len() < super::SCAN_PAGE_ENVELOPES - 2 {
        prefix.push("r0", json!({"type":"fixture_note"}));
    }
    prefix.result(
        "r0",
        "read",
        json!({"preview":"2: actual guide","truncated":true}),
    );
    let first = commit_origins(&store, "s0", prefix).await;
    assert_eq!(first.last().expect("file result").seq, 256);
    store.close().await.expect("mid-turn close");
    let store = haider_core::SqliteStoreHandle::open(root.path())
        .await
        .expect("reopen");
    let mut suffix = Journal::default();
    suffix.completed_read("r0", "skills/guide/SKILL.md", "completed");
    suffix.result(
        "r0",
        "read",
        json!({"preview":"file.txt","truncated":false,
        "data":{"kind":"fs_read","entries_seen":1,"collapsed_entries":0}}),
    );
    suffix.completed_read("r0", "skills/folder/SKILL.md", "completed");
    suffix.attempt("r0", 1);
    let mut update = usage(1, 10);
    update["request"]["output"] = json!(2);
    update["request"]["normalized"]["billed_output"] = json!(2);
    suffix.push("r0", update);
    suffix.push("r0", usage(1, 10));
    suffix.push("r0", json!({"type":"run_state","state":"done"}));
    let second = commit_origins(&store, "s0", suffix).await;
    assert_eq!(second[0].seq, 257);
    for depth in 1..=3 {
        let session = format!("s{depth}");
        let record = store
            .delegation_for_child_session(SessionId::new(&session))
            .await
            .expect("lookup")
            .expect("child");
        assert_eq!(record.depth, depth);
        let mut j = Journal::default();
        for ordinal in 1..=if depth == 3 { 2 } else { 1 } {
            let mut fact = usage(ordinal, 10);
            fact["scope"]["request_kind"] = json!("delegated_agent");
            fact["scope"]["agent"] = json!(record.agent_id);
            j.attempt(record.child_run_id.as_str(), ordinal);
            j.push(record.child_run_id.as_str(), fact);
        }
        for e in &mut j.0 {
            e.agent_id = Some(record.agent_id.clone());
        }
        commit_origins(&store, &session, j).await;
    }
    origin_session(&store, "auto", true).await;
    let mut auto = Journal::default();
    auto.push("automatic", usage(1, 10));
    commit_origins(&store, "auto", auto).await;

    // The copied prefix has no account. The child makes one new accounted request.
    origin_session(&store, "source", false).await;
    let mut source = Journal::default();
    let mut unowned = usage(1, 10);
    unowned["account"] = Value::Null;
    unowned["request"]["account"] = Value::Null;
    source.push("src", unowned);
    source.push(
        "src",
        json!({"type":"node_committed","node":"cut","kind":{"kind":"user_turn","text":"fixture"}}),
    );
    source.push("src", json!({"type":"run_state","state":"done"}));
    let committed = commit_origins(&store, "source", source).await;
    store
        .fork_session(haider_store::SessionForkCommand {
            command_id: "fork".into(),
            request_json: "{}".into(),
            request_digest: blake3::hash(b"{}").to_hex().to_string(),
            source_session_id: SessionId::new("source"),
            session_id: SessionId::new("copy"),
            worker_generation: store.worker_generation(),
            source_branch_id: None,
            fork_node_id: NodeId::new("cut"),
            fork_seq: committed[1].seq,
            name: None,
            metafork: None,
            audit_event_id: EventId::new("audit"),
            device_id: DeviceId::new("test"),
        })
        .await
        .expect("fork");
    let mut fork = Journal::default();
    fork.push("fork-run", usage(1, 10));
    commit_origins(&store, "copy", fork).await;

    let before = origin_journals(&store).await;
    assert!(before.iter().any(|e| e.session_id.as_str() == "copy"
        && e.run_id.as_ref().is_some_and(|run| run.as_str() == "src")
        && e.payload.type_tag() == Some("usage")));
    // Use the real ledger writer with a closed UTC slot, independent of the test clock.
    let mut closed = before.clone();
    for event in &mut closed {
        event.committed_at_ms = 1_700_000_000_000;
    }
    let slots = haider_store::reduce_journal_usage(&closed);
    assert_eq!(slots.len(), 1);
    let (address, slot) = slots.first_key_value().expect("slot");
    haider_store::UsageLedgerWriter::new(
        root.path(),
        store.cached_profile_installation_id(),
        "fixture",
    )
    .append_slot(address, slot, false)
    .expect("persist history");
    let history = store
        .usage_history_range(address.date.clone(), 1)
        .await
        .expect("range");
    let counters = history[0].total.as_ref().expect("measured");
    assert_eq!(
        (
            counters.requests,
            counters.input_tokens,
            counters.output_tokens,
            counters.cache_read_tokens
        ),
        (8, 800, 56, 80)
    );

    let http = Arc::new(StubHttp::new([]));
    let service = service_with_clock(
        vec![descriptor("fake", "fixture", AuthMethod::ApiKey)],
        None,
        http.clone(),
        Arc::new(AtomicU64::new(1_700_000_000_000)),
    );
    let report = service.report(&store).await.expect("report");
    let wire: UsageReportV1 =
        serde_json::from_slice(&serde_json::to_vec(&report).expect("encode")).expect("decode");
    assert_eq!(wire.accounts.len(), 1);
    let local = &wire.accounts[0].local;
    assert_eq!(
        (local.input_tokens, local.output_tokens, local.cached_tokens),
        (700, 49, 70)
    );
    assert_eq!(wire.attribution.len(), 1);
    let group = &wire.attribution[0];
    assert_eq!(group.cache.hits, 8);
    assert_eq!(group.origins.len(), 6);
    for (owner, requests) in [
        (Origin::Main, 2),
        (
            Origin::SkillRead {
                name: "guide".into(),
            },
            1,
        ),
        (
            Origin::Subagent {
                id: "agent-1".into(),
            },
            1,
        ),
        (
            Origin::Subagent {
                id: "agent-2".into(),
            },
            1,
        ),
        (
            Origin::Subagent {
                id: "agent-3".into(),
            },
            2,
        ),
        (Origin::Automation { id: "auto".into() }, 1),
    ] {
        let row = group
            .origins
            .iter()
            .find(|r| r.origin == owner)
            .expect("expected owner");
        assert_eq!(row.tokens.total(), Some(107 * requests));
    }
    assert_eq!(service.report(&store).await.expect("repeat"), report);
    assert_eq!(
        store
            .usage_history_range(address.date.clone(), 1)
            .await
            .expect("history after"),
        history
    );
    assert_eq!(origin_journals(&store).await, before);
    assert_eq!(http.calls(), 0);
    store.close().await.expect("close");
}

#[tokio::test]
async fn cached_quota_meter_rejects_stale_and_overage_funded_snapshots() {
    let now = 1_777_075_200_000;
    let clock = Arc::new(AtomicU64::new(now));
    let http = Arc::new(StubHttp::new([]));
    let service = service_with_clock(
        ["haider-code", "openai-oauth", "anthropic-oauth"]
            .into_iter()
            .map(|provider| {
                descriptor(
                    provider,
                    "synthetic-meter",
                    if provider == "haider-code" {
                        AuthMethod::ApiKey
                    } else {
                        AuthMethod::OAuth
                    },
                )
            })
            .collect(),
        None,
        http.clone(),
        clock.clone(),
    );
    let alias = CredentialAlias::new("synthetic-meter");
    let (_root, store) = empty_store().await;
    for (credits, topup, reset, age, cached, future_receipt, expected) in [
        (0.0, false, now + 900_000, 0, false, false, true),
        (0.0, false, now + 900_000, 300_000, false, false, true),
        (0.0, false, now + 900_000, 300_001, false, false, false),
        (0.0, false, now, 0, false, false, false),
        (0.0, false, now - 1, 0, false, false, false),
        (0.01, false, now + 900_000, 0, false, false, false),
        (0.0, true, now + 900_000, 0, false, false, false),
        (5.0, true, now + 900_000, 0, false, false, false),
        (5.0, false, now + 900_000, 300_001, false, false, false),
        (0.0, true, now + 900_000, 300_001, false, false, false),
        (0.0, false, now + 900_000, 0, true, false, false),
        (5.0, false, now + 900_000, 0, true, false, false),
        (0.0, true, now + 900_000, 0, true, false, false),
        (0.0, false, now + 900_000, 0, false, true, false),
        (5.0, false, now + 900_000, 0, false, true, false),
        (0.0, true, now + 900_000, 0, false, true, false),
    ] {
        clock.store(
            if future_receipt { now + 1 } else { now - age },
            Ordering::SeqCst,
        );
        service
            .capture_haider_code_plan_status(
                &store,
                alias.clone(),
                HaiderCodePlanSnapshotV1 {
                    plan: None,
                    plan_label: None,
                    weekly_allowance: Some(HaiderCodeWeeklyAllowanceV1 {
                        percent_remaining: Some(0.0),
                        state: None,
                        resets_at_ms: Some(reset),
                        grace_until_ms: None,
                    }),
                    usage_credits_usd: Some(credits),
                    auto_topup_enabled: Some(topup),
                    hold: None,
                    models_live: None,
                    refresh_after_s: None,
                    cached: Some(cached),
                },
                PlanMeterValues {
                    weekly_percent_remaining: Some(0),
                    credits: None,
                    hold: None,
                },
            )
            .await
            .expect("capture synthetic meter");
        clock.store(now, Ordering::SeqCst);
        assert_eq!(
            service.overage_funded("haider-code", &alias).await,
            !cached && !future_receipt && age <= 300_000 && (credits > 0.0 || topup)
        );
        assert!(!service.overage_funded("openai-oauth", &alias).await);
        assert_eq!(
            service
                .cached_limit("haider-code", &alias, "unknown", "fake-model")
                .await
                .is_some(),
            expected,
            "credits={credits} topup={topup} reset={reset} age={age} cached={cached} future_receipt={future_receipt}"
        );
    }
    for provider in ["openai-oauth", "anthropic-oauth"] {
        for (reset, fetched_at_ms, expected) in [
            (now + 900_000, now, true),
            (now, now, false),
            (now - 1, now, false),
            (now + 900_000, now - 300_001, false),
            (now + 900_000, now + 1, false),
        ] {
            service.cache.lock().await.insert(
                (provider.to_owned(), alias.clone()),
                MeterCacheEntry {
                    fetched_at_ms,
                    outcome: Ok(MeterReading {
                        windows: vec![UsageWindowV1 {
                            window: "weekly".into(),
                            utilization: 1.0,
                            resets_at_ms: Some(reset),
                            label: None,
                        }],
                        basis_points: vec![10_000],
                        plan: None,
                        reset_credits: None,
                        previous_resets: vec![],
                    }),
                    fresh: false,
                    token_identity: OpenAiTokenIdentity::default(),
                },
            );
            assert_eq!(
                service
                    .cached_limit(provider, &alias, "unknown", "fake-model")
                    .await
                    .is_some(),
                expected,
                "{provider} reset={reset} fetched_at_ms={fetched_at_ms}"
            );
        }
    }
    assert_eq!(http.calls(), 0);
}

#[tokio::test]
async fn haider_code_runtime_only_parks_genuine_quota_with_fresh_unfunded_meter() {
    use haider_core::{HarnessActor, HarnessConfig, MemoryStore, SubmitTurn};
    use haider_protocol::state::RunState;
    use haider_provider::{FakeProvider, FakeStep, ProviderErrorKind};
    use tokio::time::{Duration, timeout};

    let now = super::system_now_ms();
    let clock = Arc::new(AtomicU64::new(now));
    let http = Arc::new(StubHttp::new([]));
    let service = Arc::new(service_with_clock(
        vec![descriptor(
            "haider-code",
            "synthetic-meter-runtime",
            AuthMethod::ApiKey,
        )],
        None,
        http.clone(),
        clock.clone(),
    ));
    let alias = CredentialAlias::new("synthetic-meter-runtime");
    let (_root, plan_store) = empty_store().await;
    for (credits, topup, reset, age, cached, future_receipt, genuine_park) in [
        (
            0.0,
            false,
            now + 3 * 24 * 60 * 60 * 1_000,
            0,
            false,
            false,
            true,
        ),
        (
            0.0,
            false,
            now + 3 * 24 * 60 * 60 * 1_000,
            300_001,
            false,
            false,
            false,
        ),
        (0.0, false, now - 1, 0, false, false, false),
        (
            5.0,
            false,
            now + 3 * 24 * 60 * 60 * 1_000,
            0,
            false,
            false,
            false,
        ),
        (
            0.0,
            true,
            now + 3 * 24 * 60 * 60 * 1_000,
            0,
            false,
            false,
            false,
        ),
        (
            0.0,
            false,
            now + 3 * 24 * 60 * 60 * 1_000,
            0,
            true,
            false,
            false,
        ),
        (
            5.0,
            false,
            now + 3 * 24 * 60 * 60 * 1_000,
            0,
            true,
            false,
            false,
        ),
        (
            0.0,
            false,
            now + 3 * 24 * 60 * 60 * 1_000,
            0,
            false,
            true,
            false,
        ),
    ] {
        clock.store(
            if future_receipt { now + 1 } else { now - age },
            Ordering::SeqCst,
        );
        service
            .capture_haider_code_plan_status(
                &plan_store,
                alias.clone(),
                HaiderCodePlanSnapshotV1 {
                    plan: None,
                    plan_label: None,
                    weekly_allowance: Some(HaiderCodeWeeklyAllowanceV1 {
                        percent_remaining: Some(0.0),
                        state: None,
                        resets_at_ms: Some(reset),
                        grace_until_ms: None,
                    }),
                    usage_credits_usd: Some(credits),
                    auto_topup_enabled: Some(topup),
                    hold: None,
                    models_live: None,
                    refresh_after_s: None,
                    cached: Some(cached),
                },
                PlanMeterValues::default(),
            )
            .await
            .expect("capture synthetic status");
        clock.store(now, Ordering::SeqCst);
        for (kind, retry_after_ms) in [
            (ProviderErrorKind::RateLimited, Some(2_000)),
            (ProviderErrorKind::RateLimited, None),
            (ProviderErrorKind::QuotaExhausted, None),
            (ProviderErrorKind::QuotaExhausted, Some(2_000)),
            (ProviderErrorKind::QuotaExhausted, Some(60_000)),
        ] {
            let mut config = HarnessConfig::for_session(
                SessionId::new("meter-runtime"),
                DeviceId::new("synthetic"),
                1,
                1,
            );
            config.usage_scope.provider = "haider-code".into();
            config.usage_scope.auth_scope = "api_key".into();
            config.usage_account = Some(alias.clone());
            config.quota_account = service.current_identity("haider-code", &alias).await;
            config.usage_limit_meter = Some(service.clone());
            let provider = Arc::new(FakeProvider::new(vec![FakeStep::Error {
                kind,
                message: "synthetic rejection".into(),
                retry_after_ms,
            }]));
            let handle =
                HarnessActor::spawn(config, provider.clone(), Arc::new(MemoryStore::new()));
            let mut events = handle.subscribe();
            let turn = handle
                .submit_turn(SubmitTurn::new("quota class probe"))
                .await
                .expect("turn");
            let decision = timeout(Duration::from_secs(2), async {
                loop {
                    match events
                        .recv()
                        .await
                        .expect("event")
                        .payload
                        .decode_event()
                        .expect("typed")
                    {
                        EventPayload::RunParked(_) => break "parked",
                        EventPayload::RunState(RunState::Retrying { .. }) => break "retrying",
                        EventPayload::RunState(RunState::Errored) => break "errored",
                        _ => {}
                    }
                }
            })
            .await
            .expect("bounded classification");
            let expected = if kind == ProviderErrorKind::RateLimited {
                "retrying"
            } else if genuine_park && retry_after_ms.is_none() {
                "parked"
            } else {
                "errored"
            };
            assert_eq!(
                decision, expected,
                "kind={kind:?} retry={retry_after_ms:?} credits={credits} topup={topup} reset={reset} age={age}"
            );
            turn.cancel();
            timeout(Duration::from_millis(200), turn.wait())
                .await
                .expect("cancel promptly")
                .expect("settled outcome");
            assert_eq!(provider.requests().len(), 1, "no request while parked");
        }
    }
    assert_eq!(http.calls(), 0, "classification never fetches a meter");
}

// Independent Astra diagnostics, appended only in an isolated git-archive copy.
async fn astra_check_replaced_meter(provider: &str) {
    let now = 1_777_075_200_000;
    let clock = Arc::new(AtomicU64::new(now));
    let http = Arc::new(StubHttp::new([]));
    let original = descriptor(provider, "reused-alias", AuthMethod::OAuth);
    let alias = original.alias.clone();
    let service = service_with_clock(vec![original.clone()], None, http.clone(), clock);
    service.cache.lock().await.insert(
        (provider.to_owned(), alias.clone()),
        MeterCacheEntry {
            fetched_at_ms: now,
            outcome: Ok(MeterReading {
                windows: vec![UsageWindowV1 {
                    window: "weekly".into(),
                    utilization: 1.0,
                    resets_at_ms: Some(now + 3 * 24 * 60 * 60 * 1_000),
                    label: None,
                }],
                basis_points: vec![10_000],
                plan: None,
                reset_credits: None,
                previous_resets: vec![],
            }),
            fresh: false,
            token_identity: OpenAiTokenIdentity::default(),
        },
    );
    assert!(
        service
            .cached_limit(provider, &alias, "unknown", "fake-model")
            .await
            .is_some(),
        "same account control"
    );
    assert!(
        service
            .cached_limit(
                provider,
                &CredentialAlias::new("other-alias"),
                "unknown",
                "fake-model"
            )
            .await
            .is_none(),
        "different alias control"
    );
    let mut replacement = original;
    replacement.identity = "replacement@example.invalid".into();
    replacement.created_at_ms = Some(now);
    *service.snapshot.lock().expect("snapshot") = vec![replacement];
    let inherited = service
        .cached_limit(provider, &alias, "unknown", "fake-model")
        .await;
    assert_eq!(http.calls(), 0, "no live meter/credit/reset request");
    assert!(
        inherited.is_none(),
        "new account under reused alias inherited old quota: {inherited:?}"
    );
}
#[tokio::test]
async fn astra_meter_codex_reauth_identity_does_not_inherit_old_reset() {
    astra_check_replaced_meter("openai-oauth").await;
}
#[tokio::test]
async fn astra_meter_anthropic_reauth_identity_does_not_inherit_old_reset() {
    astra_check_replaced_meter("anthropic-oauth").await;
}

#[tokio::test(start_paused = true)]
async fn astra_meter_actual_cache_lock_does_not_hold_run_cancellation() {
    use haider_core::{HarnessActor, HarnessConfig, MemoryStore, SubmitTurn};
    use haider_protocol::state::RunState;
    use haider_provider::{FakeProvider, FakeStep};
    use tokio::time::{Duration, timeout};
    let clock = Arc::new(AtomicU64::new(1_777_075_200_000));
    let descriptor = descriptor("openai-oauth", "synthetic-lock", AuthMethod::OAuth);
    let alias = descriptor.alias.clone();
    let service = Arc::new(service_with_clock(
        vec![descriptor],
        None,
        Arc::new(StubHttp::new([])),
        clock,
    ));
    // metered() holds this exact mutex over its 15-second bounded HTTP fetch.
    // Hold it explicitly to make the same overlap deterministic without egress.
    let cache_guard = service.cache.lock().await;
    let provider = Arc::new(FakeProvider::new(vec![FakeStep::ReplayHttpError {
        family: "openai".into(),
        status: 429,
        body: r#"{"error":{"type":"usage_limit_reached"}}"#.into(),
    }]));
    let mut cfg = HarnessConfig::for_session(
        SessionId::new("astra-cache-cancel"),
        DeviceId::new("synthetic"),
        17,
        23,
    );
    cfg.usage_scope.provider = "openai-oauth".into();
    cfg.quota_account = service.current_identity("openai-oauth", &alias).await;
    cfg.usage_account = Some(alias);
    cfg.usage_limit_meter = Some(service.clone());
    let actor = HarnessActor::spawn(cfg, provider.clone(), Arc::new(MemoryStore::new()));
    let turn = actor
        .submit_turn(SubmitTurn::new("synthetic held-cache cancellation"))
        .await
        .expect("turn");
    timeout(Duration::from_secs(10), async {
        while provider.requests().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("provider error path entered");
    tokio::time::sleep(Duration::from_millis(100)).await;
    turn.cancel();
    let wait = turn.wait();
    tokio::pin!(wait);
    let prompt = timeout(Duration::from_secs(2), &mut wait).await;
    let cancelled_before_unlock = prompt.is_ok();
    drop(cache_guard);
    let outcome = match prompt {
        Ok(outcome) => outcome.expect("outcome"),
        Err(_) => timeout(Duration::from_secs(10), &mut wait)
            .await
            .expect("unlocked actor")
            .expect("outcome"),
    };
    assert_eq!(outcome.state, RunState::Cancelled);
    assert!(
        cancelled_before_unlock,
        "real UsageReportService cache lookup held cancellation until its mutex was released"
    );
}

struct PendingIncarnationHttp {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    calls: AtomicU64,
}
#[async_trait::async_trait]
impl UsageMeterHttp for PendingIncarnationHttp {
    async fn get(
        &self,
        _: &str,
        _: &SecretHandle,
        _: &[(&'static str, &'static str)],
        _: Option<&str>,
    ) -> Result<super::UsageMeterHttpResponse, MeterUnavailable> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.release.notified().await;
        Ok(super::UsageMeterHttpResponse {
            status: 200,
            body: ANTHROPIC_LIVE_BODY.as_bytes().to_vec(),
            retry_after: None,
        })
    }
}

#[tokio::test]
async fn pending_meter_fetch_never_locks_cache_and_discards_replaced_or_removed_accounts() {
    for schedule in ["unchanged", "replace", "remove", "readd", "cosmetic"] {
        let mut original = openai_descriptor("pending-alias", "stable-account");
        original.provider = "anthropic-oauth".into();
        let http = Arc::new(PendingIncarnationHttp {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            calls: AtomicU64::new(0),
        });
        let service = Arc::new(service_with_clock(
            vec![
                original.clone(),
                openai_descriptor("other-alias", "other-account"),
            ],
            Some(Arc::new(StubTokens {
                bytes: b"synthetic-meter-token".to_vec(),
            })),
            http.clone(),
            Arc::new(AtomicU64::new(1_777_075_200_000)),
        ));
        let fetching = {
            let service = service.clone();
            let original = original.clone();
            tokio::spawn(async move {
                service
                    .metered(
                        haider_provider::UsageMeterEndpoint::AnthropicOauth,
                        &original,
                    )
                    .await
            })
        };
        http.entered.notified().await;
        let guard = tokio::time::timeout(Duration::from_secs(2), service.cache.lock())
            .await
            .expect("HTTP must not hold the cache mutex");
        drop(guard);
        assert!(
            tokio::time::timeout(
                Duration::from_secs(2),
                service.cached_limit(
                    "openai-oauth",
                    &CredentialAlias::new("other-alias"),
                    "weekly",
                    "fake-model"
                )
            )
            .await
            .expect("another alias does not wait on this HTTP")
            .is_none()
        );
        {
            let mut accounts = service.snapshot.lock().expect("snapshot");
            match schedule {
                "replace" => accounts[0].identity = "other@example.invalid".into(),
                "remove" => accounts.clear(),
                "readd" => {
                    accounts.clear();
                    let mut next = original.clone();
                    next.created_at_ms = Some(2);
                    accounts.push(next);
                }
                "cosmetic" => {
                    accounts[0].active = false;
                    accounts[0].label = Some("renamed".into());
                    accounts[0].status = CredentialStatus::Limited {
                        until_ms: 1_777_075_201_000,
                        window: None,
                        reset_unknown: false,
                        additional_windows: Vec::new(),
                    };
                    let identity = accounts[0].account_identity.as_mut().expect("identity");
                    identity.display_name = Some("renamed".into());
                    identity.plan = Some("refreshed-plan".into());
                    identity.captured_at += 1;
                    identity.verified = true;
                }
                _ => {}
            }
        }
        http.release.notify_one();
        let result = fetching.await.expect("fetch task");
        let unchanged = matches!(schedule, "unchanged" | "cosmetic");
        assert_eq!(result.outcome.is_ok(), unchanged, "{schedule}");
        assert_eq!(
            service
                .cache
                .lock()
                .await
                .contains_key(&(original.provider.clone(), original.alias.clone())),
            unchanged,
            "{schedule}"
        );
        assert_eq!(http.calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn durable_add_revision_fences_alias_reuse_even_with_identical_descriptor_and_clock() {
    let account = descriptor("anthropic-oauth", "same-metadata", AuthMethod::OAuth);
    let alias = account.alias.clone();
    let (_root, store) = empty_store().await;
    let add = |command: &'static str| {
        let store = store.clone();
        let account = account.clone();
        async move {
            let request =
                serde_json::json!({"alias":account.alias,"provider":account.provider}).to_string();
            store
                .account_add_claim_receipt(command.into(), command.into(), request)
                .await
                .expect("claim synthetic add");
            store
                .finalize_account_add_receipt(
                    command.into(),
                    haider_store::AccountAddReceiptResponse {
                        descriptor: account,
                    },
                )
                .await
                .expect("commit synthetic add")
        }
    };
    let first = add("first-add").await;
    let service = service_with_clock(
        vec![account.clone()],
        Some(Arc::new(StubTokens {
            bytes: b"synthetic".to_vec(),
        })),
        Arc::new(StubHttp::new([(
            haider_provider::UsageMeterEndpoint::AnthropicOauth
                .url()
                .to_owned(),
            (200, ANTHROPIC_LIVE_BODY.as_bytes().to_vec()),
        )])),
        Arc::new(AtomicU64::new(1_777_075_200_000)),
    )
    .with_account_store(store.clone());
    let reading = service
        .metered(
            haider_provider::UsageMeterEndpoint::AnthropicOauth,
            &account,
        )
        .await;
    assert!(reading.outcome.is_ok());
    let original_identity = service
        .current_identity(&account.provider, &alias)
        .await
        .expect("account");
    assert_eq!(original_identity.revision, Some(first));
    let second = add("second-add").await;
    assert!(second > first);
    assert!(!service.account_is_current(&original_identity).await);
    assert!(
        service
            .cached_meter(
                &service
                    .current_identity(&account.provider, &alias)
                    .await
                    .expect("replacement")
            )
            .await
            .is_none()
    );
}

#[tokio::test]
async fn headless_held_plan_cannot_fund_or_limit_a_replaced_account() {
    for credits in [0.0, 5.0] {
        let account = descriptor("haider-code", "held-plan-alias", AuthMethod::ApiKey);
        let alias = account.alias.clone();
        let now = 1_777_075_200_000;
        let http = Arc::new(StubHttp::new([]));
        let service = service_with_clock(
            vec![account],
            None,
            http.clone(),
            Arc::new(AtomicU64::new(now)),
        );
        let (_root, store) = empty_store().await;
        let mut plan = match classify_account_response(200, br#"{"plan":"go","weekly_allowance":{"percent_remaining":0,"resets_at":"2026-05-01T00:00:00Z"},"usage_credits_usd":0,"auto_topup_enabled":false}"#) {
            PlanFetchOutcome::Snapshot(reading) => reading.snapshot,
            other => panic!("synthetic plan: {other:?}"),
        };
        let original_identity = service
            .current_identity("haider-code", &alias)
            .await
            .expect("original identity");
        plan.weekly_allowance.as_mut().expect("weekly").resets_at_ms = Some(now + 60_000);
        plan.usage_credits_usd = Some(credits);
        service
            .capture_haider_code_plan_status(
                &store,
                alias.clone(),
                plan.clone(),
                PlanMeterValues::default(),
            )
            .await
            .expect("capture");
        assert_eq!(
            service.overage_funded("haider-code", &alias).await,
            credits > 0.0
        );
        assert_eq!(
            service
                .cached_limit("haider-code", &alias, "weekly", "fake-model")
                .await
                .is_some(),
            credits == 0.0
        );
        service.snapshot.lock().expect("snapshot")[0].created_at_ms = Some(now);
        assert!(!service.overage_funded("haider-code", &alias).await);
        assert!(
            service
                .cached_limit("haider-code", &alias, "weekly", "fake-model")
                .await
                .is_none()
        );
        let mut late_plan = plan;
        late_plan.usage_credits_usd = Some(10.0);
        late_plan.auto_topup_enabled = Some(true);
        service
            .capture_haider_code_plan_for_account(
                &store,
                alias.clone(),
                late_plan,
                PlanMeterValues::default(),
                original_identity,
            )
            .await
            .expect("late reply is dropped");
        assert!(!service.overage_funded("haider-code", &alias).await);
        let report = service.report(&store).await.expect("report");
        assert_eq!(report.accounts[0].meter, AccountMeterStateV1::LocalOnly);
        assert_eq!(http.calls(), 0);
    }
}

#[tokio::test]
async fn held_plan_reply_waiting_on_cache_lock_is_dropped_after_alias_replacement() {
    let account = descriptor("haider-code", "pending-plan-alias", AuthMethod::ApiKey);
    let alias = account.alias.clone();
    let now = 1_777_075_200_000;
    let service = service_with_clock(
        vec![account],
        None,
        Arc::new(StubHttp::new([])),
        Arc::new(AtomicU64::new(now)),
    );
    let (_root, store) = empty_store().await;
    let identity = service
        .current_identity("haider-code", &alias)
        .await
        .expect("identity");
    let plan = match classify_account_response(200, br#"{"plan":"go","weekly_allowance":{"percent_remaining":0,"resets_at":"2026-05-01T00:00:00Z"},"usage_credits_usd":5,"auto_topup_enabled":false}"#) {
        PlanFetchOutcome::Snapshot(reading) => reading.snapshot,
        other => panic!("synthetic plan: {other:?}"),
    };
    let held = service.haider_code_plans.lock().await;
    let capture = service.capture_haider_code_plan_for_account(
        &store,
        alias.clone(),
        plan,
        PlanMeterValues {
            weekly_percent_remaining: Some(0),
            ..PlanMeterValues::default()
        },
        identity,
    );
    tokio::pin!(capture);
    // The identity checks above this mutex perform no I/O in this fixture.
    // Polling to Pending therefore proves the reply reached the held lock.
    tokio::select! {
        biased;
        result = &mut capture => panic!("capture bypassed the held cache: {result:?}"),
        () = tokio::task::yield_now() => {},
    }
    service.snapshot.lock().expect("snapshot")[0].created_at_ms = Some(now);
    drop(held);
    capture.await.expect("stale reply is dropped");
    assert!(service.haider_code_plans.lock().await.is_empty());
    assert!(!service.overage_funded("haider-code", &alias).await);
    assert!(
        store
            .usage_history_day("2026-04-25".into())
            .await
            .expect("history")
            .is_none()
    );
}

#[tokio::test]
async fn legacy_api_intake_revision_also_fences_held_plan_reuse() {
    let account = descriptor("haider-code", "legacy-plan", AuthMethod::ApiKey);
    let alias = account.alias.clone();
    let (_root, store) = empty_store().await;
    let service = service_with_clock(
        vec![account.clone()],
        None,
        Arc::new(StubHttp::new([])),
        Arc::new(AtomicU64::new(1_000_000)),
    )
    .with_account_store(store.clone());
    let before = service
        .current_identity("haider-code", &alias)
        .await
        .expect("old identity");
    let request = serde_json::json!({"provider":"haider-code","resolved_model":"fake-model","physical_alias":alias}).to_string();
    store
        .login_claim_receipt("legacy-new-login".into(), "new-login".into(), request)
        .await
        .expect("claim public login metadata");
    let revision = store
        .finalize_login_receipt(
            "legacy-new-login".into(),
            haider_store::LoginReceiptResponse {
                descriptor: account,
            },
        )
        .await
        .expect("commit public login metadata");
    let current = service
        .current_identity("haider-code", &alias)
        .await
        .expect("replacement identity");
    assert_eq!(current.revision, Some(revision));
    assert!(!current.matches(&before));
}

#[test]
fn completed_incarnation_query_cannot_revalidate_identical_alias_reuse() {
    use std::future::Future;
    use std::sync::{Condvar, Mutex};
    use std::task::{Context, Waker};

    struct ReleaseGate(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for ReleaseGate {
        fn drop(&mut self) {
            let mut release = self.0.0.lock().unwrap_or_else(|error| error.into_inner());
            *release = true;
            self.0.1.notify_one();
        }
    }

    // The pinned lookup is polled manually. A single blocking worker and FIFO
    // sentinel prove its database read has finished before the replacement;
    // no sleeps or machine-speed assumptions select the schedule.
    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(async {
            let account = descriptor("anthropic-oauth", "identical-reused-alias", AuthMethod::OAuth);
            let alias = account.alias.clone();
            let (_root, store) = empty_store().await;
            let add = |command: &'static str| {
                let store = store.clone();
                let account = account.clone();
                async move {
                    store.account_add_claim_receipt(
                        command.into(), command.into(),
                        serde_json::json!({"alias": account.alias, "provider": account.provider}).to_string(),
                    ).await.expect("claim synthetic intake");
                    store.finalize_account_add_receipt(
                        command.into(),
                        haider_store::AccountAddReceiptResponse { descriptor: account },
                    ).await.expect("commit synthetic intake")
                }
            };
            let first = add("first-identical-intake").await;
            let http = Arc::new(StubHttp::new([]));
            let service = service_with_clock(
                vec![account.clone()], None, http.clone(),
                Arc::new(AtomicU64::new(1_777_075_200_000)),
            ).with_account_store(store.clone());
            let original = service.current_identity(&account.provider, &alias).await.expect("first identity");
            assert_eq!(original.revision, Some(first));

            let gate = Arc::new((Mutex::new(false), Condvar::new()));
            let release_gate = ReleaseGate(gate.clone());
            let (entered, occupying) = tokio::sync::oneshot::channel();
            let blocker_gate = gate.clone();
            let blocker = tokio::task::spawn_blocking(move || {
                entered.send(()).expect("worker entered");
                let mut release = blocker_gate.0.lock().expect("gate lock");
                while !*release {
                    release = blocker_gate.1.wait(release).expect("gate wait");
                }
            });
            occupying.await.expect("blocking worker occupied");
            let mut lookup = Box::pin(service.account_is_current(&original));
            let mut context = Context::from_waker(Waker::noop());
            assert!(lookup.as_mut().poll(&mut context).is_pending());
            let sentinel = tokio::task::spawn_blocking(|| ());
            drop(release_gate);
            sentinel.await.expect("metadata read finished before sentinel");
            blocker.await.expect("blocking worker released");

            let replacement = add("second-identical-intake").await;
            assert!(replacement > first);
            assert!(
                !lookup.await,
                "completed metadata read must not validate a retired alias incarnation"
            );
            assert!(!service.account_is_current(&original).await);
            let latest = service.current_identity(&account.provider, &alias).await.expect("replacement identity");
            assert_eq!(latest.revision, Some(replacement));
            assert_eq!(http.calls.load(Ordering::SeqCst), 0, "metadata test must never fetch a meter");
        });
}
