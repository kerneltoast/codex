use super::Config;
use codex_models_manager::ModelsManagerConfig;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;

pub(super) fn validate(window: Option<i64>, threshold: Option<i64>) -> std::io::Result<()> {
    for (name, value) in [
        ("max_subagent_context_window", window),
        ("subagent_auto_compact_token_limit", threshold),
    ] {
        if value.is_some_and(|limit| limit < 1) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{name} must be at least 1"),
            ));
        }
    }
    Ok(())
}

impl Config {
    pub(crate) fn has_subagent_context_limits(&self, source: &SessionSource) -> bool {
        matches!(
            source,
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
        ) && (self.max_subagent_context_window.is_some()
            || self.subagent_auto_compact_token_limit.is_some())
    }

    pub(crate) fn auto_compact_token_limit_for_session(
        &self,
        source: &SessionSource,
    ) -> Option<i64> {
        if self.has_subagent_context_limits(source) {
            self.subagent_auto_compact_token_limit
                .or(self.model_auto_compact_token_limit)
        } else {
            self.model_auto_compact_token_limit
        }
    }

    pub(crate) fn models_manager_config_for_session(
        &self,
        source: &SessionSource,
    ) -> ModelsManagerConfig {
        ModelsManagerConfig {
            model_context_window_limit: self
                .max_subagent_context_window
                .filter(|_| self.has_subagent_context_limits(source)),
            model_auto_compact_token_limit: self.auto_compact_token_limit_for_session(source),
            ..self.to_models_manager_config()
        }
    }
}
