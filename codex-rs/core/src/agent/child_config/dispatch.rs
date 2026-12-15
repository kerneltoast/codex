//! Validate an explicit selection against the role, catalog, and current authentication

use super::SpawnConfigVersion;
use super::find_spawn_agent_model_name;
use crate::config::Config;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use codex_models_manager::manager::RefreshStrategy;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSource;

pub(super) async fn apply_selection(
    session: &Session,
    step_context: &StepContext,
    config: &mut Config,
    version: SpawnConfigVersion,
    role_locks_model: bool,
    requested_model: &str,
    requested_effort: Option<ReasoningEffort>,
) -> Result<(), String> {
    let turn = step_context.turn.as_ref();
    let model_overrides_enabled = version == SpawnConfigVersion::V1
        || turn
            .config
            .multi_agent_v2
            .expose_spawn_agent_model_overrides;
    if role_locks_model {
        let model = config
            .model
            .as_deref()
            .ok_or("spawn_agent could not resolve the role's model")?;
        if requested_model != model {
            return Err(format!(
                "This role requires model `{model}`; specify that model or choose a different permitted role."
            ));
        }
    } else {
        if !model_overrides_enabled && config.model.as_deref() != Some(requested_model) {
            let model = config
                .model
                .as_deref()
                .ok_or("spawn_agent could not resolve the configured child model")?;
            return Err(format!(
                "Model overrides are disabled. Specify the configured child model `{model}`."
            ));
        }
        // Captured and explicitly configured models may be absent from the offline
        // picker. Confirming either preserves support for custom providers.
        config.model = Some(
            if requested_model == step_context.settings.model_info.slug
                || turn.config.agent_default_subagent_model.as_deref() == Some(requested_model)
            {
                requested_model.to_string()
            } else {
                let available_models = session
                    .services
                    .models_manager
                    .list_models(RefreshStrategy::Offline, config.http_client_factory())
                    .await;
                find_spawn_agent_model_name(
                    &available_models,
                    requested_model,
                    turn.multi_agent_version,
                )?
            },
        );
    }
    let model = config
        .model
        .as_deref()
        .ok_or("spawn_agent could not resolve the child model")?;
    let selected_model;
    let model_info = if model == step_context.settings.model_info.slug {
        step_context.settings.model_info.as_ref()
    } else {
        selected_model = session
            .services
            .models_manager
            .get_model_info(model, &config.to_models_manager_config())
            .await;
        &selected_model
    };
    if version == SpawnConfigVersion::V2
        && model_info.multi_agent_version == Some(MultiAgentVersion::Disabled)
    {
        return Err(format!(
            "Model `{model}` does not support multi-agent V2. Choose a compatible model or role."
        ));
    }
    if !model_info.supported_in_api
        && !session
            .services
            .models_manager
            .auth_manager()
            .is_some_and(codex_login::AuthManager::current_auth_uses_codex_backend)
    {
        return Err(format!(
            "Model `{model}` is unavailable with the current authentication. Choose an available model or role."
        ));
    }
    apply_effort(
        model,
        &model_info.supported_reasoning_levels,
        &mut config.model_reasoning_effort,
        requested_effort,
    )
}

fn apply_effort(
    model: &str,
    supported: &[ReasoningEffortPreset],
    configured: &mut Option<ReasoningEffort>,
    requested_effort: Option<ReasoningEffort>,
) -> Result<(), String> {
    let choices = || dispatch_effort_choices(supported);
    if let Some(locked) = configured.as_ref() {
        if !dispatch_efforts(supported).any(|effort| effort == locked) {
            return Err(format!(
                "This role requires `{locked}`, which cannot be dispatched on `{model}`. Choose another permitted role or do the task locally."
            ));
        }
        if requested_effort.as_ref() != Some(locked) {
            return Err(format!(
                "This role requires reasoning_effort `{locked}`; retry with that effort or use a different permitted role."
            ));
        }
    } else {
        let requested = requested_effort.ok_or_else(|| format!(
            "spawn_agent requires reasoning_effort. Choose an effort for this task and retry. {}", choices()
        ))?;
        if !is_dispatchable_effort(&requested) {
            return Err(format!("Subagents cannot use Ultra. {}", choices()));
        }
        if !dispatch_efforts(supported).any(|effort| effort == &requested) {
            return Err(format!(
                "Reasoning effort `{requested}` is not supported for model `{model}`. {}",
                choices()
            ));
        }
        *configured = Some(requested);
    }
    Ok(())
}

pub(crate) fn is_dispatchable_effort(effort: &ReasoningEffort) -> bool {
    !effort.as_str().trim().eq_ignore_ascii_case("ultra")
}

pub(crate) fn dispatch_efforts(
    levels: &[ReasoningEffortPreset],
) -> impl Iterator<Item = &ReasoningEffort> {
    levels
        .iter()
        .map(|preset| &preset.effort)
        .filter(|effort| is_dispatchable_effort(effort))
}

fn dispatch_effort_choices(levels: &[ReasoningEffortPreset]) -> String {
    let supported = dispatch_efforts(levels)
        .map(ReasoningEffort::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if supported.is_empty() {
        "This model advertises no usable subagent effort; do the task locally or use another authorized model.".to_string()
    } else {
        format!("Supported subagent reasoning efforts: {supported}.")
    }
}

pub(crate) fn check_subagent_dispatch(
    source: &SessionSource,
    thread_source: Option<&ThreadSource>,
    selected: Option<&ReasoningEffort>,
    model: &ModelInfo,
) -> Result<(), String> {
    let subagent = match source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. }) => true,
        SessionSource::Internal(_)
        | SessionSource::SubAgent(
            SubAgentSource::Review | SubAgentSource::Compact | SubAgentSource::MemoryConsolidation,
        ) => false,
        _ => matches!(thread_source, Some(ThreadSource::Subagent)),
    };
    if subagent
        && selected
            .or(model.default_reasoning_level.as_ref())
            .is_some_and(|effort| !is_dispatchable_effort(effort))
    {
        return Err(format!(
            "Subagents cannot use Ultra. {}",
            dispatch_effort_choices(&model.supported_reasoning_levels)
        ));
    }
    Ok(())
}
