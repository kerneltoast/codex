//! A fresh, account-bound read of the same usage endpoint used by the account UI

use crate::config::Config;
use crate::function_tool::FunctionCallError;
use crate::runtime_auth::RuntimeAuthSlot;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::get_account_usage_spec::GET_ACCOUNT_USAGE_TOOL_NAME;
use crate::tools::handlers::get_account_usage_spec::create_get_account_usage_tool;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use chrono::DateTime;
use chrono::SecondsFormat;
use chrono::Utc;
use codex_backend_client::Client as BackendClient;
use codex_features::Feature;
use codex_login::AuthManager;
use codex_protocol::auth::AuthMode;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::RateLimitWindow;
use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const WEEKLY_WINDOW_MINUTES: i64 = 7 * 24 * 60;

pub struct GetAccountUsageHandler;

impl GetAccountUsageHandler {
    pub(crate) fn available(turn: &TurnContext) -> bool {
        // Account usage is visible to the model. A provider name doesn't
        // establish the destination since even the built-in provider accepts a
        // base URL override.
        turn.config.features.enabled(Feature::GetAccountUsage)
            && turn.config.model_provider_id == codex_model_provider_info::OPENAI_PROVIDER_ID
            && turn
                .provider
                .info()
                .base_url
                .as_deref()
                .is_none_or(codex_http_client::is_openai_api_url)
    }
}

#[derive(Debug, Serialize)]
struct AccountUsage {
    status: &'static str,
    source: &'static str,
    fetched_at: Option<String>,
    reason: Option<&'static str>,
    message: Option<&'static str>,
    ordinary_usage_allowed: Option<bool>,
    buckets: Vec<UsageBucket>,
}

#[derive(Debug, Serialize)]
struct UsageBucket {
    limit_id: Option<String>,
    limit_name: Option<String>,
    normal_model_slug: Option<String>,
    primary: Option<UsageWindow>,
    secondary: Option<UsageWindow>,
}

#[derive(Debug, Serialize)]
struct UsageWindow {
    window_minutes: Option<i64>,
    is_weekly: Option<bool>,
    used_percent: f64,
    remaining_percent: Option<f64>,
    resets_at: Option<i64>,
    reset_elapsed: Option<bool>,
}

#[derive(Debug)]
enum UsageFailure {
    NotSignedIn,
    UnsupportedAuth,
    AccountChanged,
    AccountMismatch,
    RequestFailed,
    InvalidResponse,
    Timeout,
    Cancelled,
}

impl UsageFailure {
    fn output(self) -> AccountUsage {
        let (status, reason, message) = match self {
            Self::NotSignedIn => (
                "unavailable",
                "not_signed_in",
                "Account usage is unavailable: no signed-in account.",
            ),
            Self::UnsupportedAuth => (
                "unavailable",
                "unsupported_auth",
                "Account usage requires Codex account authentication; API-key and other unsupported authentication do not provide this allowance.",
            ),
            Self::AccountChanged => (
                "unavailable",
                "account_changed",
                "The signed-in account changed during the request. No usage was returned; retry for the current account.",
            ),
            Self::AccountMismatch => (
                "error",
                "account_mismatch",
                "The usage response did not match the signed-in account. No usage was returned.",
            ),
            Self::RequestFailed => (
                "error",
                "request_failed",
                "The account usage request failed. Current remaining allowance is unknown.",
            ),
            Self::InvalidResponse => (
                "error",
                "invalid_response",
                "The account usage response contained invalid usage data. Current remaining allowance is unknown.",
            ),
            Self::Timeout => (
                "error",
                "timeout",
                "The account usage request timed out. Current remaining allowance is unknown.",
            ),
            Self::Cancelled => (
                "error",
                "cancelled",
                "The account usage request was cancelled. Current remaining allowance is unknown.",
            ),
        };
        AccountUsage {
            status,
            source: "codex_backend_usage",
            fetched_at: None,
            reason: Some(reason),
            message: Some(message),
            ordinary_usage_allowed: None,
            buckets: Vec::new(),
        }
    }
}

impl UsageWindow {
    fn from_window(window: RateLimitWindow, fetched_at: i64) -> Result<Self, UsageFailure> {
        if !window.used_percent.is_finite() || window.used_percent < 0.0 {
            return Err(UsageFailure::InvalidResponse);
        }
        let reset_elapsed = window.resets_at.map(|reset| reset <= fetched_at);
        Ok(Self {
            window_minutes: window.window_minutes,
            is_weekly: window
                .window_minutes
                .map(|minutes| minutes == WEEKLY_WINDOW_MINUTES),
            used_percent: window.used_percent,
            remaining_percent: (reset_elapsed != Some(true))
                .then_some((100.0 - window.used_percent).clamp(0.0, 100.0)),
            resets_at: window.resets_at,
            reset_elapsed,
        })
    }
}

impl AccountUsage {
    fn from_snapshots(
        snapshots: Vec<RateLimitSnapshot>,
        fetched_at: DateTime<Utc>,
    ) -> Result<Self, UsageFailure> {
        let map_window = |window| UsageWindow::from_window(window, fetched_at.timestamp());
        let buckets = snapshots
            .into_iter()
            .map(|snapshot| {
                Ok(UsageBucket {
                    limit_id: snapshot.limit_id,
                    limit_name: snapshot.limit_name,
                    normal_model_slug: snapshot.normal_model_slug,
                    primary: snapshot.primary.map(map_window).transpose()?,
                    secondary: snapshot.secondary.map(map_window).transpose()?,
                })
            })
            .collect::<Result<Vec<_>, UsageFailure>>()?;
        let has_windows = buckets
            .iter()
            .any(|bucket| bucket.primary.is_some() || bucket.secondary.is_some());
        let available = buckets
            .iter()
            .flat_map(|bucket| [&bucket.primary, &bucket.secondary])
            .flatten()
            .any(|window| window.reset_elapsed != Some(true));
        Ok(Self {
            status: if available {
                "available"
            } else {
                "unavailable"
            },
            source: "codex_backend_usage",
            fetched_at: Some(fetched_at.to_rfc3339_opts(SecondsFormat::Millis, true)),
            reason: if available {
                None
            } else if has_windows {
                Some("expired_usage_windows")
            } else {
                Some("no_usage_windows")
            },
            message: if available {
                None
            } else if has_windows {
                Some(
                    "All reported usage windows have elapsed reset times. Current remaining allowance is unknown.",
                )
            } else {
                Some("The backend returned no usage windows. Remaining allowance is unknown.")
            },
            ordinary_usage_allowed: None,
            buckets,
        })
    }
}

/// Bound authentication, runtime preparation, the HTTP read, and the final identity check together
async fn read_account_usage(
    auth_manager: &Arc<AuthManager>,
    config: &Config,
    runtime_auth: &RuntimeAuthSlot,
    cancellation_token: &CancellationToken,
    timeout: Duration,
) -> AccountUsage {
    tokio::select! {
        biased;
        _ = cancellation_token.cancelled() => UsageFailure::Cancelled.output(),
        result = tokio::time::timeout(timeout, fetch_account_usage(auth_manager, config, runtime_auth)) => {
            match result {
                Ok(Ok(usage)) => usage,
                Ok(Err(error)) => error.output(),
                Err(_) => UsageFailure::Timeout.output(),
            }
        }
    }
}

async fn fetch_account_usage(
    auth_manager: &Arc<AuthManager>,
    config: &Config,
    runtime_auth: &RuntimeAuthSlot,
) -> Result<AccountUsage, UsageFailure> {
    let (auth, http_client_factory) = auth_manager
        .auth_with_http_client_factory()
        .await
        .ok_or(UsageFailure::NotSignedIn)?;
    if !auth.uses_codex_backend() || auth.api_auth_mode() == AuthMode::Headers {
        return Err(UsageFailure::UnsupportedAuth);
    }
    let owner = auth_manager
        .auth_owner_for(&auth)
        .ok_or(UsageFailure::AccountChanged)?;
    let account_id = auth.get_account_id();
    let user_id = auth.get_chatgpt_user_id();
    let runtime = if config.features.enabled(Feature::RuntimeAgentInstances) {
        codex_model_provider::validate_runtime_destination(Some(&config.chatgpt_base_url))
            .map_err(|_| UsageFailure::RequestFailed)?;
        if codex_runtime_agent_instance::is_openai_api_url(&config.chatgpt_base_url) {
            let runtime = runtime_auth.get().ok_or(UsageFailure::RequestFailed)?;
            Some((Arc::clone(runtime), config.runtime_auth_mode))
        } else {
            None
        }
    } else {
        None
    };
    let client = BackendClient::from_auth_with_runtime_without_redirects(
        config.chatgpt_base_url.clone(),
        &auth,
        http_client_factory,
        runtime.as_ref(),
        &Default::default(),
    )
    .await
    .map_err(|_| UsageFailure::RequestFailed)?;
    // The passive UI path does not opt in to Reserve or redeem any reset credits.
    // Do not forward backend error bodies: they can contain sensitive request/account details.
    let response = client
        .get_rate_limits_with_reset_credits()
        .await
        .map_err(|_| UsageFailure::RequestFailed)?;
    let fetched_at = Utc::now();

    // Refresh external auth before validating the retained owner. The generation also detects
    // an account switching away and back while the request is in flight.
    let active_auth = auth_manager
        .auth()
        .await
        .ok_or(UsageFailure::AccountChanged)?;
    if !owner.is_current()
        || active_auth.api_auth_mode() != auth.api_auth_mode()
        || active_auth.get_account_id() != account_id
        || active_auth.get_chatgpt_user_id() != user_id
    {
        return Err(UsageFailure::AccountChanged);
    }
    // Older backend versions omit identity fields. A present identity must agree with the
    // captured account; absent fields never manufacture a different account selection.
    if response
        .account_id
        .as_ref()
        .is_some_and(|id| Some(id) != account_id.as_ref())
        || response
            .user_id
            .as_ref()
            .is_some_and(|id| Some(id) != user_id.as_ref())
    {
        return Err(UsageFailure::AccountMismatch);
    }
    let mut usage = AccountUsage::from_snapshots(response.rate_limits, fetched_at)?;
    usage.ordinary_usage_allowed = response.ordinary_usage_allowed;
    Ok(usage)
}

impl ToolExecutor<ToolInvocation> for GetAccountUsageHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(GET_ACCOUNT_USAGE_TOOL_NAME)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        create_get_account_usage_tool()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let ToolPayload::Function { arguments } = &invocation.payload else {
                return Err(FunctionCallError::RespondToModel(
                    "get_account_usage requires an empty argument object".to_string(),
                ));
            };
            let arguments: Value = parse_arguments(arguments)?;
            if !arguments.as_object().is_some_and(serde_json::Map::is_empty) {
                return Err(FunctionCallError::RespondToModel(
                    "get_account_usage accepts no arguments or account selectors; pass {}"
                        .to_string(),
                ));
            }
            let turn = &invocation.step_context.turn;
            if !Self::available(turn)
                || !turn.provider.runtime_base_url().await.is_ok_and(|url| {
                    url.as_deref()
                        .is_none_or(codex_http_client::is_openai_api_url)
                })
            {
                return Err(FunctionCallError::RespondToModel(
                    "Account usage is unavailable for this provider.".to_string(),
                ));
            }
            let usage = read_account_usage(
                &invocation.session.services.auth_manager,
                &invocation.step_context.turn.config,
                &invocation.session.services.runtime_auth,
                &invocation.cancellation_token,
                REQUEST_TIMEOUT,
            )
            .await;
            let success = usage.status == "available";
            let value = serde_json::to_value(usage).map_err(|_| {
                FunctionCallError::RespondToModel("Could not serialize account usage.".to_string())
            })?;
            Ok(boxed_tool_output(JsonToolOutput::with_success(
                value,
                Some(success),
            )))
        })
    }
}

impl CoreToolRuntime for GetAccountUsageHandler {}
