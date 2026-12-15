use super::ApiProvider;
use super::ModelClient;
use super::with_default_stream_exclusions;
use std::time::Duration;

impl ModelClient {
    pub fn with_pro_reasoning(mut self, config: &crate::config::Config) -> Self {
        self.requested_pro_reasoning = Some(config.model_pro_reasoning);
        self.configured_provider_id = Some(config.model_provider_id.clone());
        self.model_pro_reasoning = config.model_pro_reasoning
            && config.model_provider_id == codex_model_provider_info::OPENAI_PROVIDER_ID
            && self.state.provider.info().is_openai();
        self
    }

    pub(super) fn uses_pro_reasoning(&self, model: &str) -> bool {
        self.model_pro_reasoning && codex_model_provider_info::supports_pro_reasoning(model)
    }

    pub(super) fn supports_websockets(&self) -> bool {
        !self.model_pro_reasoning && self.state.provider.info().supports_websockets
    }

    pub(super) fn http_provider(&self, provider: ApiProvider) -> ApiProvider {
        let mut provider = with_default_stream_exclusions(provider);
        if self.model_pro_reasoning {
            // Pro responses can remain idle for several minutes
            provider.stream_idle_timeout = Duration::from_secs(30 * 60);
        }
        provider
    }
}
