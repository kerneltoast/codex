//! Prepares child configuration from captured step settings and requested overrides.
//!
//! Model-initiated spawns must name a model and effort. Fresh and full-history
//! spawns share model eligibility checks, role restrictions, and live runtime policy.

use crate::agent::host::AgentRuntimeServices;
use crate::agent::role::DEFAULT_ROLE_NAME;
use crate::agent::role::apply_role_to_config;
use crate::config::Config;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use codex_features::Feature;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::models::BaseInstructions;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::find_model;
use codex_protocol::protocol::MultiAgentVersion;

mod dispatch;

pub(crate) use dispatch::check_subagent_dispatch;
pub(crate) use dispatch::dispatch_efforts;
pub(crate) use dispatch::is_dispatchable_effort;

pub(crate) const MAX_SPAWN_AGENT_MODEL_OVERRIDES: usize = 16;

pub(crate) fn model_supports_multi_agent_backend(
    model: &ModelPreset,
    multi_agent_version: MultiAgentVersion,
) -> bool {
    !multi_agent_version.uses_v2_runtime()
        || model.multi_agent_version != Some(MultiAgentVersion::Disabled)
}

/// Selects the existing spawn tool's role-inheritance rules.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpawnConfigVersion {
    V1,
    V2,
}

pub(crate) struct SpawnConfigOptions<'a> {
    pub(crate) version: SpawnConfigVersion,
    pub(crate) full_history_fork: bool,
    pub(crate) role_name: Option<&'a str>,
    pub(crate) model: Option<&'a str>,
    pub(crate) reasoning_effort: Option<ReasoningEffort>,
    pub(crate) service_tier: Option<String>,
}

pub(crate) struct PreparedSpawnConfig {
    /// The explicit choice for this child. Config retains the tier it would otherwise inherit.
    pub(crate) service_tier: Option<String>,
    pub(crate) config: Config,
    pub(crate) role_name: Option<String>,
}

/// Resolves child settings before starting the thread, retaining the invoking tool's precedence.
pub(crate) async fn prepare_agent_spawn_config(
    session: &Session,
    step_context: &StepContext,
    options: SpawnConfigOptions<'_>,
) -> Result<PreparedSpawnConfig, String> {
    let requested_model = options
        .model
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .ok_or("spawn_agent requires model. Choose a model for this task and retry.")?;
    let turn = step_context.turn.as_ref();
    let mut config =
        build_agent_spawn_config(&session.get_base_instructions().await, step_context)?;
    if options.version == SpawnConfigVersion::V1 && options.full_history_fork {
        reject_full_fork_agent_type_override(options.role_name)?;
    }
    if let Some(model) = &turn.config.agent_default_subagent_model {
        config.model = Some(model.clone());
    }
    config.model_reasoning_effort = None;
    let shares_service_tier = match &session.agent_runtime {
        AgentRuntimeServices::Controller => true,
        AgentRuntimeServices::Host(services) => services.service_tier.is_some(),
    };
    if !shares_service_tier
        && turn
            .initial_settings
            .spawn_service_tier_override()
            .is_none()
    {
        // Inherit the parent's thread preference before applying child role overrides.
        config.service_tier = session.thread_settings_snapshot().await.service_tier;
    }
    let role_locks_model = if !options.full_history_fork
        || (options.version == SpawnConfigVersion::V2 && options.role_name.is_some())
    {
        let role_locks_model = apply_role_to_config(&mut config, options.role_name).await?;
        if options.version == SpawnConfigVersion::V2
            && options.full_history_fork
            && config.developer_instructions.is_none()
        {
            config
                .developer_instructions
                .clone_from(&turn.developer_instructions);
        }
        role_locks_model
    } else {
        false
    };
    dispatch::apply_selection(
        session,
        step_context,
        &mut config,
        options.version,
        role_locks_model,
        requested_model,
        options.reasoning_effort,
    )
    .await?;
    let requested_tier = options
        .service_tier
        .filter(|_| turn.config.multi_agent_v2.expose_spawn_agent_service_tier);
    if shares_service_tier || requested_tier.is_some() {
        apply_spawn_agent_service_tier(session, &mut config, requested_tier.as_deref()).await?;
    }
    apply_spawn_agent_runtime_overrides(&mut config, turn)?;

    // Remember an applied configured default so cold reload reapplies its restrictions.
    let role_name = options
        .role_name
        .or_else(|| {
            (options.version == SpawnConfigVersion::V2
                && !options.full_history_fork
                && config
                    .agent_roles
                    .get(DEFAULT_ROLE_NAME)
                    .is_some_and(|role| role.config_file.is_some()))
            .then_some(DEFAULT_ROLE_NAME)
        })
        .map(str::to_owned);
    Ok(PreparedSpawnConfig {
        config,
        role_name,
        service_tier: requested_tier,
    })
}

/// Builds the base config snapshot for a newly spawned sub-agent.
///
/// The returned config starts from the parent's effective config and then refreshes the
/// model selection and reasoning settings captured for the invoking step, plus the turn's
/// runtime approval policy, sandbox, and cwd. Role-specific overrides are layered
/// after this step; skipping this helper and cloning stale config state directly can send the child
/// agent out with the wrong provider or runtime policy.
pub(crate) fn build_agent_spawn_config(
    base_instructions: &BaseInstructions,
    step_context: &StepContext,
) -> Result<Config, String> {
    let mut config = build_agent_shared_config(step_context.turn.as_ref())?;
    let settings = &step_context.settings;
    config.model = Some(settings.model_info.slug.clone());
    config.model_reasoning_effort = settings.effective_reasoning_effort();
    config.model_reasoning_summary = Some(settings.reasoning_summary);
    config.base_instructions = Some(base_instructions.text.clone());
    config.base_instructions_provenance = base_instructions.provenance.clone();
    Ok(config)
}

pub(crate) fn build_agent_resume_config(turn: &TurnContext) -> Result<Config, String> {
    let mut config = build_agent_shared_config(turn)?;
    // For resume, keep base instructions sourced from rollout/session metadata.
    config.base_instructions = None;
    config.base_instructions_provenance = None;
    Ok(config)
}

fn build_agent_shared_config(turn: &TurnContext) -> Result<Config, String> {
    let base_config = turn.config.clone();
    let mut config = (*base_config).clone();
    // Both spawn and resume need the ordinary tier, even when the caller uses its own.
    if let Some(tier) = turn.initial_settings.spawn_service_tier_override() {
        config.service_tier.clone_from(&tier.inherited_service_tier);
    }
    if config
        .features
        .enabled(Feature::SubagentDefaultContextLimits)
    {
        config.model_context_window = None;
        config.model_auto_compact_token_limit = None;
    }
    // Preserve activation for history forks without freezing the parent's model-owned prompts.
    // Fresh child startup restores configured preferences from the retained snapshot.
    config.token_budget = turn.configured_token_budget.clone();
    if let Some(thread_namespaces) = &turn.overridden_direct_only_tool_namespaces {
        config
            .code_mode
            .direct_only_tool_namespaces
            .clone_from(thread_namespaces);
    }
    config.model = Some(turn.model_info().slug.clone());
    config.model_provider = turn.provider.info().clone();
    config.model_reasoning_effort = turn
        .reasoning_effort()
        .or(turn.model_info().default_reasoning_level.as_ref())
        .cloned();
    config.model_reasoning_summary = Some(turn.reasoning_summary());
    config.developer_instructions = inherited_developer_instructions(turn);
    apply_spawn_agent_runtime_overrides(&mut config, turn)?;

    Ok(config)
}

pub(crate) fn inherited_developer_instructions(turn: &TurnContext) -> Option<String> {
    if turn.multi_agent_version.uses_v2_runtime()
        && let Some(instructions) = &turn.config.multi_agent_v2.subagent_developer_instructions
    {
        return Some(instructions.clone());
    }
    turn.developer_instructions.clone()
}

fn reject_full_fork_agent_type_override(agent_type: Option<&str>) -> Result<(), String> {
    if agent_type.is_some() {
        return Err(
            "Full-history forked agents inherit the parent agent type; omit agent_type, or spawn without a full-history fork.".to_string());
    }
    Ok(())
}

/// Copies runtime-only turn state onto a child config before it is handed to `AgentControl`.
///
/// These values are chosen by the live turn rather than persisted config, so leaving them stale can
/// make a child agent disagree with its parent about approval policy, cwd, or sandboxing.
fn apply_spawn_agent_runtime_overrides(
    config: &mut Config,
    turn: &TurnContext,
) -> Result<(), String> {
    config
        .permissions
        .approval_policy
        .set(turn.approval_policy())
        .map_err(|err| format!("approval_policy is invalid: {err}"))?;
    config.approvals_reviewer = turn.config.approvals_reviewer;
    config
        .spawn_environment_ids
        .clone_from(&turn.config.spawn_environment_ids);
    #[allow(deprecated)]
    let turn_cwd = turn.cwd.clone();
    config.cwd = turn_cwd;
    config
        .permissions
        .set_permission_profile_from_session_snapshot(
            turn.config
                .permissions
                .permission_profile_state()
                .snapshot(),
        )
        .map_err(|err| format!("permission_profile is invalid: {err}"))?;
    Ok(())
}

pub(crate) async fn apply_spawn_agent_service_tier(
    session: &Session,
    config: &mut Config,
    requested: Option<&str>,
) -> Result<(), String> {
    if requested.is_none() {
        config.service_tier =
            crate::agent::host::service_tier(session, config.service_tier.take()).await;
    }
    let Some(service_tier) = requested.or(config.service_tier.as_deref()) else {
        return Ok(());
    };
    if service_tier == SERVICE_TIER_DEFAULT_REQUEST_VALUE {
        return Ok(());
    }

    let model = config.model.clone().ok_or_else(|| {
        "spawn_agent could not resolve the child model for service tier validation".to_string()
    })?;
    let model_info = session
        .services
        .models_manager
        .get_model_info(model.as_str(), &config.to_models_manager_config())
        .await;

    let supported = model_info.supports_service_tier(service_tier);
    if requested.is_some()
        && (!supported
            || !config.features.service_tier_enabled(service_tier)
            || !crate::client_common::provider_allows_service_tier(
                &config.model_provider,
                &model_info,
                service_tier,
            ))
    {
        return Err(format!(
            "Service tier `{service_tier}` is unavailable for model `{model}`. Omit service_tier to inherit the usual tier."
        ));
    }
    if !supported {
        config.service_tier = None;
    }
    Ok(())
}

fn find_spawn_agent_model_name(
    available_models: &[ModelPreset],
    requested_model: &str,
    multi_agent_version: MultiAgentVersion,
) -> Result<String, String> {
    let eligible = available_models
        .iter()
        .filter(|model| model_supports_multi_agent_backend(model, multi_agent_version));
    find_model(eligible, requested_model, MAX_SPAWN_AGENT_MODEL_OVERRIDES)
        .map(|model| model.model.clone())
        .map_err(|available| {
            let available = available.join(", ");
            if available.is_empty() {
                format!(
                    "Unknown model `{requested_model}` for spawn_agent. No compatible models are listed; name a configured model or do the task locally."
                )
            } else {
                format!(
                    "Unknown model `{requested_model}` for spawn_agent. Choose an available model: {available}"
                )
            }
        })
}
