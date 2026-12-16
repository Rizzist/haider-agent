//! Status-aware provider credential resolution.
//!
//! Owned invariant — ROTATION IS A SEAM, NOT A POLICY: when the active
//! credential is currently limited or expired, this module invokes
//! [`RotationCallback`] exactly once and applies the decision mechanically,
//! with a single hop — an unusable rotation target is reported as an error,
//! never re-delegated. The deciding policy lives outside this crate.

use std::time::{SystemTime, UNIX_EPOCH};

use haider_protocol::credential::{CredentialDescriptor, CredentialStatus, RotationCause};
use haider_protocol::error::ErrorCode;
use haider_protocol::ids::CredentialAlias;

use crate::{AccountStore, AccountsResult, SecretHandle, StoreLike, Vault, accounts_error};

/// The decision returned when an active credential is currently rate-limited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RotationDecision {
    /// Resolve this alternate alias for the current request.
    RotateTo(CredentialAlias),
    /// Leave selection unchanged and report a retryable limited error.
    Wait,
    /// Leave selection unchanged and report a non-retryable limited error.
    Stop,
}

/// Why credential resolution is asking the one-hop rotation policy.
///
/// Authentication failures are intentionally not represented as invented
/// rate-limit deadlines. Both map to the protocol's honest `Error` cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RotationTrigger {
    RateLimit {
        until_ms: u64,
        window: Option<String>,
        reset_unknown: bool,
    },
    AuthExpired,
    RefreshFailed,
}

/// A model-specific weekly exhaustion must not mask a healthy model on the
/// same credential. Unknown windows or ambiguous model aliases conservatively
/// cover the whole account.
#[must_use]
pub fn limited_window_covers_model(window: Option<&str>, model: Option<&str>) -> bool {
    window_model_family(window)
        .zip(model.and_then(named_model_family))
        .is_none_or(|(limited, requested)| limited == requested)
}

/// A cached model-only meter may fill an unknown window only when the
/// request names that model family. Unknown aliases cannot establish that a
/// model-only exhaustion applies. Authoritative preflight stays conservative.
#[must_use]
pub fn limited_meter_window_covers_model(window: Option<&str>, model: &str) -> bool {
    window_model_family(window).is_none_or(|family| named_model_family(model) == Some(family))
}

fn window_model_family(window: Option<&str>) -> Option<&'static str> {
    match window {
        Some("weekly_opus") => Some("opus"),
        Some("weekly_sonnet") => Some("sonnet"),
        _ => None,
    }
}

fn named_model_family(model: &str) -> Option<&'static str> {
    let lower = model.to_ascii_lowercase();
    let mut families = ["opus", "sonnet", "haiku"].into_iter().filter(|family| {
        lower
            .split(|character: char| !character.is_alphanumeric())
            .any(|token| token == *family)
    });
    let first = families.next()?;
    families.next().is_none().then_some(first)
}

/// The latest active reset among every quota window that covers `model`.
/// A credential is usable only after all applicable windows clear. Unknown
/// resets use their durable local re-probe instant as `until_ms`.
#[must_use]
pub fn limited_status_for_model<'a>(
    status: &'a CredentialStatus,
    model: Option<&str>,
    now_ms: u64,
) -> Option<(u64, Option<&'a str>, bool)> {
    limited_status_for_model_filtered(status, model, now_ms, false)
}

/// Usage preflight accepts only explicitly classified windows. A legacy or
/// transient cooldown without a window retains its existing retry behavior.
#[must_use]
pub fn limited_usage_status_for_model<'a>(
    status: &'a CredentialStatus,
    model: Option<&str>,
    now_ms: u64,
) -> Option<(u64, Option<&'a str>, bool)> {
    limited_status_for_model_filtered(status, model, now_ms, true)
}

fn limited_status_for_model_filtered<'a>(
    status: &'a CredentialStatus,
    model: Option<&str>,
    now_ms: u64,
    usage_only: bool,
) -> Option<(u64, Option<&'a str>, bool)> {
    let CredentialStatus::Limited {
        until_ms,
        window,
        reset_unknown,
        additional_windows,
    } = status
    else {
        return None;
    };
    std::iter::once((*until_ms, window.as_deref(), *reset_unknown))
        .chain(
            additional_windows
                .iter()
                .map(|extra| (extra.until_ms, extra.window.as_deref(), extra.reset_unknown)),
        )
        .filter(|(_, window, reset_unknown)| !usage_only || window.is_some() || *reset_unknown)
        .filter(|(until, window, _)| *until > now_ms && limited_window_covers_model(*window, model))
        .max_by_key(|(until, _, _)| *until)
}

impl RotationTrigger {
    #[must_use]
    pub fn cause(&self) -> RotationCause {
        match self {
            Self::RateLimit { .. } => RotationCause::RateLimit,
            Self::AuthExpired | Self::RefreshFailed => RotationCause::Error,
        }
    }
}

/// Callback seam for the future credential-rotation policy.
///
/// This crate invokes the callback but intentionally supplies no policy.
pub trait RotationCallback: Send + Sync {
    /// Decides what to do about `alias` being rate-limited until `until_ms`.
    fn on_limited(&self, alias: &CredentialAlias, until_ms: u64) -> RotationDecision;

    /// Decides a typed rotation request. Existing limited-only policies keep
    /// their behavior; authentication failures fail closed until explicitly
    /// supported.
    fn on_rotation(&self, alias: &CredentialAlias, trigger: RotationTrigger) -> RotationDecision {
        match trigger {
            RotationTrigger::RateLimit { until_ms, .. } => self.on_limited(alias, until_ms),
            RotationTrigger::AuthExpired | RotationTrigger::RefreshFailed => RotationDecision::Stop,
        }
    }
}

/// Resolves provider descriptors and secret handles.
pub struct Resolver<'a, S, V: ?Sized, R: ?Sized> {
    accounts: &'a AccountStore<S>,
    vault: &'a V,
    rotation: &'a R,
}

impl<'a, S, V, R> Resolver<'a, S, V, R>
where
    S: StoreLike,
    V: Vault + ?Sized,
    R: RotationCallback + ?Sized,
{
    /// Creates a resolver over descriptor, vault, and rotation ports.
    #[must_use]
    pub fn new(accounts: &'a AccountStore<S>, vault: &'a V, rotation: &'a R) -> Self {
        Self {
            accounts,
            vault,
            rotation,
        }
    }

    /// Resolves the active usable credential for `provider`.
    ///
    /// A `Limited` status whose `until_ms` has passed counts as usable and
    /// does not invoke the rotation callback.
    pub fn resolve_for_provider(
        &self,
        provider: &str,
    ) -> AccountsResult<(CredentialDescriptor, SecretHandle)> {
        let descriptor = self.resolve_descriptor_for_provider(provider)?;
        self.resolve_descriptor(descriptor)
    }

    /// Selects the active usable descriptor without resolving secret bytes.
    ///
    /// Daemon account services use this half of the resolver while they own
    /// descriptor state, then release that ownership before awaiting vault or
    /// refresh I/O.
    pub fn resolve_descriptor_for_provider(
        &self,
        provider: &str,
    ) -> AccountsResult<CredentialDescriptor> {
        self.resolve_descriptor_for_provider_model(provider, None)
    }

    /// Selects a credential for a particular model, honoring scoped weekly
    /// limits without treating them as account-wide bans.
    pub fn resolve_descriptor_for_provider_model(
        &self,
        provider: &str,
        model: Option<&str>,
    ) -> AccountsResult<CredentialDescriptor> {
        let now_ms = system_now_ms()?;
        let active = self
            .accounts
            .active_for_provider(provider)
            .cloned()
            .ok_or_else(|| {
                accounts_error(
                    ErrorCode::CredentialMissing,
                    format!("provider `{provider}` has no active credential"),
                    false,
                )
            })?;

        match &active.status {
            CredentialStatus::Ok => Ok(active),
            CredentialStatus::Limited { .. } => {
                let Some((until_ms, window, reset_unknown)) =
                    limited_status_for_model(&active.status, model, now_ms)
                else {
                    return Ok(active);
                };
                self.resolve_alternate_descriptor_for_model(
                    provider,
                    &active.alias,
                    RotationTrigger::RateLimit {
                        until_ms,
                        window: window.map(str::to_owned),
                        reset_unknown,
                    },
                    model,
                )
            }
            CredentialStatus::Expired => self.resolve_alternate_descriptor(
                provider,
                &active.alias,
                RotationTrigger::AuthExpired,
            ),
            CredentialStatus::NeedsAttention { .. } => self.resolve_alternate_descriptor(
                provider,
                &active.alias,
                RotationTrigger::AuthExpired,
            ),
            CredentialStatus::Revoked => Err(unusable(&active.alias, "revoked")),
        }
    }

    /// Applies the rotation callback's decision for a currently-limited active
    /// credential. Single hop: a `RotateTo` target must belong to `provider`
    /// and be usable now, otherwise the resolution fails without another
    /// callback round.
    pub fn resolve_alternate(
        &self,
        provider: &str,
        active_alias: &CredentialAlias,
        trigger: RotationTrigger,
    ) -> AccountsResult<(CredentialDescriptor, SecretHandle)> {
        let descriptor = self.resolve_alternate_descriptor(provider, active_alias, trigger)?;
        self.resolve_descriptor(descriptor)
    }

    /// Applies the one-hop alternate checks without resolving secret bytes.
    ///
    /// This is the single load-bearing helper for every trigger: policy is
    /// invoked once, and the selected target must be same-provider and usable
    /// now. An unusable target is never offered back to policy.
    pub fn resolve_alternate_descriptor(
        &self,
        provider: &str,
        active_alias: &CredentialAlias,
        trigger: RotationTrigger,
    ) -> AccountsResult<CredentialDescriptor> {
        self.resolve_alternate_descriptor_for_model(provider, active_alias, trigger, None)
    }

    /// Model-aware one-hop alternate validation for provider window limits.
    pub fn resolve_alternate_descriptor_for_model(
        &self,
        provider: &str,
        active_alias: &CredentialAlias,
        trigger: RotationTrigger,
        model: Option<&str>,
    ) -> AccountsResult<CredentialDescriptor> {
        match self.rotation.on_rotation(active_alias, trigger.clone()) {
            RotationDecision::RotateTo(alias) => {
                let alternate = self.accounts.get(&alias).cloned().ok_or_else(|| {
                    accounts_error(
                        ErrorCode::CredentialMissing,
                        format!("rotation selected unknown credential alias `{alias}`"),
                        false,
                    )
                })?;
                if alternate.provider != provider {
                    return Err(accounts_error(
                        ErrorCode::InvalidArgument,
                        format!(
                            "rotation selected credential alias `{alias}` for provider `{}`, not `{provider}`",
                            alternate.provider
                        ),
                        false,
                    ));
                }
                match &alternate.status {
                    CredentialStatus::Ok => Ok(alternate),
                    CredentialStatus::Limited { .. } => {
                        match limited_status_for_model(&alternate.status, model, system_now_ms()?) {
                            Some((until_ms, _, _)) => {
                                Err(limited(&alternate.alias, until_ms, true))
                            }
                            None => Ok(alternate),
                        }
                    }
                    CredentialStatus::Expired => Err(unusable(&alternate.alias, "expired")),
                    CredentialStatus::NeedsAttention { .. } => {
                        Err(unusable(&alternate.alias, "needs attention"))
                    }
                    CredentialStatus::Revoked => Err(unusable(&alternate.alias, "revoked")),
                }
            }
            RotationDecision::Wait => Err(trigger_error(active_alias, trigger, true)),
            RotationDecision::Stop => Err(trigger_error(active_alias, trigger, false)),
        }
    }

    fn resolve_descriptor(
        &self,
        descriptor: CredentialDescriptor,
    ) -> AccountsResult<(CredentialDescriptor, SecretHandle)> {
        let secret = self.vault.resolve(&descriptor.alias)?;
        Ok((descriptor, secret))
    }
}

fn trigger_error(
    alias: &CredentialAlias,
    trigger: RotationTrigger,
    retryable: bool,
) -> haider_protocol::error::HaiderError {
    match trigger {
        RotationTrigger::RateLimit { until_ms, .. } => limited(alias, until_ms, retryable),
        RotationTrigger::AuthExpired => accounts_error(
            ErrorCode::Unauthorized,
            format!("credential alias `{alias}` OAuth authorization expired"),
            retryable,
        ),
        RotationTrigger::RefreshFailed => accounts_error(
            ErrorCode::Unauthorized,
            format!("credential alias `{alias}` OAuth refresh failed"),
            retryable,
        ),
    }
}

/// Current Unix time in milliseconds; errors instead of panicking on a
/// pre-epoch or absurdly far-future clock.
fn system_now_ms() -> AccountsResult<u64> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| {
            accounts_error(
                ErrorCode::Internal,
                format!("system clock is before Unix epoch: {error}"),
                false,
            )
        })?;
    u64::try_from(duration.as_millis()).map_err(|_| {
        accounts_error(
            ErrorCode::Internal,
            "current timestamp does not fit u64",
            false,
        )
    })
}

fn limited(
    alias: &CredentialAlias,
    until_ms: u64,
    retryable: bool,
) -> haider_protocol::error::HaiderError {
    accounts_error(
        ErrorCode::CredentialLimited,
        format!("credential alias `{alias}` is limited until epoch-ms {until_ms}"),
        retryable,
    )
}

fn unusable(alias: &CredentialAlias, status: &str) -> haider_protocol::error::HaiderError {
    accounts_error(
        ErrorCode::Unauthorized,
        format!("credential alias `{alias}` is {status}"),
        false,
    )
}
