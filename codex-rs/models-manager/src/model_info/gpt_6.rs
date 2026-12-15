use crate::ModelsManagerConfig;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelOrigin;

// Replaces the catalog's system prompt for every GPT-6 model
const GPT_6_INSTRUCTIONS: &str = include_str!("../../gpt-6-astra.md");
const GPT_6_ASTRA_SLUG: &str = "gpt-6-astra";
// The gpt-6-astra instructions template from OpenAI's model catalog that
// gpt-6-astra.md is based on. Replace this file's contents with a newer
// template from the catalog to re-baseline the drift warning.
const ORIGINAL_GPT_6_ASTRA_TEMPLATE: &str = include_str!("../../gpt-6-astra-original.md");

pub(super) fn apply_default_instructions(model: &mut ModelInfo, config: &ModelsManagerConfig) {
    if config.base_instructions.is_none() && is_gpt_6_model(&model.slug) {
        let messages = model.model_messages.get_or_insert_default();
        messages.instructions_template = Some(GPT_6_INSTRUCTIONS.into());
    }
}

/// Whether `slug` names a GPT-6 model, including a namespaced slug
pub fn is_gpt_6_model(slug: &str) -> bool {
    let name = slug.rsplit('/').next().unwrap_or(slug);
    name.strip_prefix("gpt-6")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '.']))
}

/// Compare the provider's prompt with the saved reference. The bundled
/// fallback can predate the reference, and a local override isn't evidence
/// that the provider has changed its instructions.
pub fn gpt_6_instructions_drift_warning(models: &[CatalogModel]) -> Option<String> {
    let template = models
        .iter()
        .find(|model| model.origin == ModelOrigin::Provider && model.slug == GPT_6_ASTRA_SLUG)?
        .model_messages
        .as_ref()?
        .instructions_template
        .as_deref()?;
    (template != ORIGINAL_GPT_6_ASTRA_TEMPLATE).then(|| {
        format!(
            "The provider's `{GPT_6_ASTRA_SLUG}` prompt differs from models-manager/gpt-6-astra-original.md. GPT-6 models still use the embedded prompt unless you override it."
        )
    })
}
