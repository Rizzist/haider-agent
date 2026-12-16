//! One completion boundary for every account command. Handlers may stage replies,
//! but cannot publish success before their lifecycle changes have completed.
use super::*;

type Delivery = Box<dyn FnOnce(Result<(), HaiderError>) + Send>;
type Deferred = Box<dyn FnOnce() -> (bool, Delivery) + Send>;

#[derive(Default)]
pub(super) struct Completion {
    deferred: Vec<Deferred>,
    automatic: bool,
}

struct ReplySink {
    target: Arc<dyn FrameSink>,
    frames: StdMutex<Vec<WireFrame>>,
}
impl FrameSink for ReplySink {
    fn try_send(&self, frame: WireFrame) -> Result<(), crate::session_hub::FrameSendError> {
        if matches!(frame, WireFrame::Response { .. }) {
            self.frames
                .lock()
                .map_err(|_| crate::session_hub::FrameSendError)?
                .push(frame);
            Ok(())
        } else {
            self.target.try_send(frame)
        }
    }
    fn max_frame_bytes(&self) -> Option<usize> {
        self.target.max_frame_bytes()
    }
    fn close_after_required_delivery_failure(&self) {
        self.target.close_after_required_delivery_failure();
    }
}
impl Completion {
    fn route(&mut self, route: &mut LoginRoute) {
        let sink = Arc::new(ReplySink {
            target: route.sink.clone(),
            frames: StdMutex::new(Vec::new()),
        });
        route.sink = sink.clone();
        self.deferred.push(Box::new(move || {
            let frames = std::mem::take(&mut *sink.frames.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
            let success = frames.iter().any(|f| matches!(f, WireFrame::Response { body, .. } if !matches!(body, ResponseBody::Error { .. })));
            (success, Box::new(move |result| {
                for mut frame in frames {
                    if let Err(error) = &result
                        && let WireFrame::Response { body, .. } = &mut frame
                        && !matches!(body, ResponseBody::Error { .. })
                    {
                        *body = ResponseBody::Error { code: ERROR_CODE_PROVIDER_ERROR.into(), message: error.message.clone(), retryable: true, data: None };
                    }
                    let _ = sink.target.try_send(frame);
                }
            }))
        }));
    }
    fn result<T: Send + 'static, E: Send + 'static>(
        &mut self,
        sender: &mut tokio::sync::oneshot::Sender<Result<T, E>>,
        error: fn(HaiderError) -> E,
    ) {
        let (proxy, mut receiver) = tokio::sync::oneshot::channel();
        let target = std::mem::replace(sender, proxy);
        self.deferred.push(Box::new(move || {
            let result = receiver.try_recv().ok();
            let success = result.as_ref().is_some_and(Result::is_ok);
            (
                success,
                Box::new(move |completion| {
                    if let Some(result) = result {
                        let result = match (result, completion) {
                            (Ok(_), Err(e)) => Err(error(e)),
                            (result, _) => result,
                        };
                        let _ = target.send(result);
                    }
                }),
            )
        }));
    }
    pub(super) async fn complete(
        self,
        outcome: Result<(), HaiderError>,
        store: &SqliteStoreHandle,
        management: Option<&ManagementSnapshot>,
        accounts: &AccountStore<Box<dyn StoreLike>>,
        providers: &ProviderRegistry<Box<dyn ProviderRegistryStoreLike>>,
    ) {
        let replies: Vec<_> = self.deferred.into_iter().map(|d| d()).collect();
        let result = match outcome {
            Err(error) => Err(error),
            Ok(()) if self.automatic || replies.iter().any(|(success, _)| *success) => {
                lifecycle::complete_command(store, management, accounts, providers).await
            }
            Ok(()) => Ok(()),
        };
        if self.automatic
            && let Err(error) = &result
        {
            tracing::warn!(?error, "source reconciliation remains pending");
        }
        for (_, deliver) in replies {
            deliver(result.clone());
        }
    }
}

/// This exhaustive registry makes a newly added command choose its completion
/// route explicitly. There is no wildcard for an unregistered mutation path.
pub(super) fn begin(
    mut command: AccountCommand,
    management: Option<&ManagementSnapshot>,
) -> (AccountCommand, Completion) {
    lifecycle::begin_command(management);
    let mut completion = Completion::default();
    match &mut command {
        AccountCommand::Login(job) => completion.route(&mut job.route),
        AccountCommand::AddOAuth(job) => completion.route(&mut job.route),
        AccountCommand::ImportOAuth(job) => completion.route(&mut job.route),
        AccountCommand::SourceAdd(job) => completion.route(&mut job.route),
        AccountCommand::SourceRemove(job) => completion.route(&mut job.route),
        AccountCommand::ImportDevice(job) => completion.route(&mut job.route),
        AccountCommand::SetActive(job) => completion.route(&mut job.route),
        AccountCommand::SetLabel(job) => completion.route(&mut job.route),
        AccountCommand::RefreshIdentity(job) => completion.route(&mut job.route),
        AccountCommand::Remove(job) => completion.route(&mut job.route),
        AccountCommand::SetDefaultModel(job) => completion.route(&mut job.route),
        AccountCommand::ConfigureProvider(job) => completion.route(&mut job.route),
        AccountCommand::RemoveProvider(job) => completion.route(&mut job.route),
        AccountCommand::SetProviderTrust(job) => completion.route(&mut job.route),
        AccountCommand::OAuthImportSources { completed }
        | AccountCommand::DeviceCandidates { completed, .. }
        | AccountCommand::SourceList { completed }
        | AccountCommand::SourceScan { completed } => completion.route(completed),
        AccountCommand::BeginOAuthRefresh { completed, .. }
        | AccountCommand::ExpireOAuthRefresh { completed, .. } => {
            completion.result(completed, |e| e)
        }
        AccountCommand::RefreshGcloud { completed, .. } => completion.result(completed, |e| e),
        AccountCommand::BeginOAuthImportHeal { completed, .. } => {
            completion.result(completed, |e| e)
        }
        AccountCommand::ApplyOAuthRefresh { completed, .. } => {
            completion.result(completed, |_| RefreshApplyError::Persist)
        }
        AccountCommand::ResolveCredential { completed, .. }
        | AccountCommand::ResolveSelectedCredential { completed, .. }
        | AccountCommand::ResolveUsageAlternate { completed, .. } => {
            completion.result(completed, |e| e)
        }
        AccountCommand::MarkLimited { completed, .. } => completion.result(completed, |e| e),
        AccountCommand::ReconcileSources => completion.automatic = true,
        // Catalog refresh has its own durable publication completion (same table).
        AccountCommand::ProbeProviderModels(_)
        | AccountCommand::RefreshProviderModels { .. }
        | AccountCommand::ProviderModelsRefreshCompleted { .. }
        | AccountCommand::RetryCatalogAfterSourceReconcile { .. }
        | AccountCommand::RefreshDeviceDiscovery { .. }
        | AccountCommand::Shutdown => {}
    }
    (command, completion)
}

#[cfg(test)]
#[path = "lifecycle_command_tests.rs"]
mod lifecycle_command_tests;
