use crate::CatalogModel;
use crate::ModelsManagerConfig;
use crate::manager::ModelsManager;
use crate::model_info::with_config_overrides;
use codex_protocol::openai_models::ModelInfo;
use std::sync::Arc;

/// Maximum raw model context for API-key sessions without long-context opt-in
pub const API_SHORT_CONTEXT_TOKEN_LIMIT: i64 = 272_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Window {
    context: Option<i64>,
    maximum: Option<i64>,
    percent: i64,
}

impl Window {
    fn capture(model: &ModelInfo) -> Self {
        Self {
            context: model.context_window,
            maximum: model.max_context_window,
            percent: model.effective_context_window_percent,
        }
    }

    fn short_api(self) -> Self {
        let maximum = self
            .maximum
            .or(self.context)
            .unwrap_or(API_SHORT_CONTEXT_TOKEN_LIMIT)
            .min(API_SHORT_CONTEXT_TOKEN_LIMIT);
        Self {
            context: self.context.map(|size| size.min(maximum)),
            maximum: Some(maximum),
            percent: self.percent.clamp(0, 100),
        }
    }

    fn configured(mut self, requested: Option<i64>, limit: Option<i64>) -> Self {
        if let Some(size) = requested {
            self.context = Some(self.maximum.map_or(size, |max| size.min(max)));
        }
        if let Some(limit) = limit
            && self
                .context
                .or(self.maximum)
                .is_none_or(|size| limit < size)
        {
            self.context = Some(limit);
        }
        self
    }

    fn apply(self, model: &mut ModelInfo) {
        model.context_window = self.context;
        model.max_context_window = self.maximum;
        model.effective_context_window_percent = self.percent;
    }
}

/// Both limits belong to one catalog snapshot. An auth change mustn't refresh
/// the model, undo a child ceiling, or replace a step's isolated instructions.
#[derive(Clone, Copy, Debug)]
pub struct PinnedContextWindow {
    configured: Window,
    short_api: Window,
}

impl PinnedContextWindow {
    pub fn from_model(model: &ModelInfo) -> Self {
        let configured = Window::capture(model);
        Self {
            configured,
            short_api: configured.short_api(),
        }
    }

    pub async fn resolve(
        manager: &dyn ModelsManager,
        slug: &str,
        mut config: ModelsManagerConfig,
    ) -> (CatalogModel, Self) {
        // Defer only the window overrides. A model without a separate maximum
        // uses its original window as the API ceiling, before caller overrides.
        let requested = config.model_context_window.take();
        let limit = config.model_context_window_limit.take();
        let long_context = config.api_long_context;
        config.api_long_context = true;
        let mut model = manager.get_model_info(slug, &config).await;
        let raw = Window::capture(&model);
        let pinned = Self {
            configured: raw.configured(requested, limit),
            short_api: raw.short_api().configured(requested, limit),
        };
        let selected = pinned.select(manager, long_context);
        if selected != raw {
            selected.apply(&mut model);
        }
        (model, pinned)
    }

    fn select(self, manager: &dyn ModelsManager, long_context: bool) -> Window {
        if !long_context && manager.uses_api_key_for_context() {
            self.short_api
        } else {
            self.configured
        }
    }

    pub fn for_current_auth(
        self,
        model: &Arc<CatalogModel>,
        manager: &dyn ModelsManager,
        long_context: bool,
    ) -> Arc<CatalogModel> {
        let selected = self.select(manager, long_context);
        if selected == Window::capture(model) {
            return Arc::clone(model);
        }
        let mut next = model.as_ref().clone();
        selected.apply(&mut next);
        Arc::new(next)
    }
}

impl ModelsManagerConfig {
    pub(crate) fn apply_context_window(&self, model: &mut ModelInfo) {
        Window::capture(model)
            .configured(self.model_context_window, self.model_context_window_limit)
            .apply(model);
    }

    pub(crate) fn apply_to_model(
        &self,
        mut entry: CatalogModel,
        uses_api_key: bool,
    ) -> CatalogModel {
        if uses_api_key && !self.api_long_context {
            Window::capture(&entry).short_api().apply(&mut entry);
        }
        entry.model = with_config_overrides(Arc::unwrap_or_clone(entry.model), self).into();
        entry
    }
}
