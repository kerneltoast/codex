use super::Config;
use codex_config::ConfigLayerSource;
use codex_model_provider_info::LEGACY_OPENAI_PRO_PROVIDER_ID;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_model_provider_info::supports_pro_reasoning;

impl Config {
    /// Forward only an invocation's explicit mode choice across the app-server boundary
    pub fn launch_pro_reasoning(&self) -> Option<bool> {
        let origins = self.config_layer_stack.origins();
        let launch = |key| {
            origins.get(key).is_some_and(|origin| {
                matches!(
                    origin.name,
                    ConfigLayerSource::SessionFlags
                        | ConfigLayerSource::User {
                            profile: Some(_),
                            ..
                        }
                )
            })
        };
        let legacy = launch("model_provider")
            && self
                .config_layer_stack
                .effective_config()
                .get("model_provider")
                .and_then(toml::Value::as_str)
                == Some(LEGACY_OPENAI_PRO_PROVIDER_ID);
        (launch("model_pro_reasoning") || legacy).then_some(self.model_pro_reasoning)
    }

    pub fn uses_pro_reasoning(&self, model: &str) -> bool {
        self.model_pro_reasoning
            && self.model_provider_id == OPENAI_PROVIDER_ID
            && supports_pro_reasoning(model)
    }

    /// Restore the old provider spelling only when no setting explicitly selects a mode
    pub fn restore_legacy_pro_reasoning(&mut self, provider: &str) {
        if provider == LEGACY_OPENAI_PRO_PROVIDER_ID
            && self
                .config_layer_stack
                .effective_config()
                .get("model_pro_reasoning")
                .is_none()
        {
            self.model_pro_reasoning = true;
        }
    }
}
