//! Applies captured Multi-Agent V2 catalog overrides and namespaces to tool specifications.
//! Parameter schemas retain harness-owned encryption annotations; execution is unchanged.

use crate::session::session::Session;
use crate::tools::context::ToolInvocation;
use crate::tools::registry::CoreToolRuntime;
use codex_tools::JsonSchema;
use codex_tools::JsonSchemaPrimitiveType;
use codex_tools::JsonSchemaType;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolExecutor;
use codex_tools::ToolExposure;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSpec;
use futures::future::BoxFuture;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Shared namespace description for native tools and host extensions.
pub const MULTI_AGENT_V2_NAMESPACE_DESCRIPTION: &str =
    "Tools for spawning and managing sub-agents.";

pub(super) fn multi_agent_v2_handler(
    handler: impl CoreToolRuntime + 'static,
    namespace: Option<&str>,
    description_override: Option<&str>,
    parameters_override: Option<&str>,
) -> Arc<dyn CoreToolRuntime> {
    let parameters_override = parameters_override.map(|parameters| -> Result<JsonSchema, &str> {
        let mut parameters = codex_tools::parse_catalog_tool_parameters(parameters)?;
        if let ToolSpec::Function(tool) = handler.spec()
            && let Some(properties) = tool.parameters.properties
        {
            if tool.name == "spawn_agent" {
                let catalog = parameters
                    .properties
                    .as_mut()
                    .ok_or("spawn_agent needs object parameters")?;
                complete_dispatch_parameters(catalog, &properties)?;
                // Catalog overrides cannot enable the selector or require it.
                if let Some(schema) = properties.get("environment_ids").cloned() {
                    catalog.insert("environment_ids".to_string(), schema);
                } else {
                    catalog.remove("environment_ids");
                }
                if let Some(tier) = properties.get("service_tier").cloned()
                    && catalog.contains_key("model")
                {
                    catalog.entry("service_tier".to_string()).or_insert(tier);
                } else {
                    catalog.remove("service_tier");
                }
                if let Some(required) = parameters.required.take() {
                    let mut required = required.into_vec();
                    required.retain(|name| {
                        name != "environment_ids"
                            && (name != "service_tier" || catalog.contains_key(name))
                    });
                    if required.iter().any(|name| {
                        (!properties.contains_key(name) && name != "agent_type")
                            || !catalog.contains_key(name)
                    }) {
                        return Err("spawn_agent schema requires an unsupported parameter");
                    }
                    parameters.required = Some(required.into_boxed_slice());
                }
            }
            // Argument transport requires these markers even without server encryption config.
            for (name, schema) in *properties {
                if schema.encrypted == Some(true) {
                    let property = parameters
                        .properties
                        .as_mut()
                        .and_then(|properties| properties.get_mut(&name))
                        .ok_or("schema omits an encrypted parameter")?;
                    property.encrypted = Some(true);
                }
            }
        }
        Ok(parameters)
    });
    if let Some(Err(reason)) = &parameters_override {
        tracing::warn!(tool = %handler.tool_name(), reason, "Invalid catalog tool parameters; using bundled parameters");
    }
    let parameters_override = parameters_override.and_then(Result::ok);
    if namespace.is_none() && description_override.is_none() && parameters_override.is_none() {
        return Arc::new(handler);
    }
    Arc::new(MultiAgentV2ToolOverrides {
        handler: Arc::new(handler),
        namespace: namespace.map(str::to_owned),
        description_override: description_override.map(str::to_owned),
        parameters_override,
    })
}

fn complete_dispatch_parameters(
    catalog_properties: &mut BTreeMap<String, JsonSchema>,
    bundled_properties: &BTreeMap<String, JsonSchema>,
) -> Result<(), &'static str> {
    // Reserved tools must keep the provider's required set. Complete the optional
    // wire inputs and replace stale routing guidance while retaining their schema.
    for name in ["model", "reasoning_effort", "fork_turns"] {
        let bundled = &bundled_properties[name];
        if let Some(property) = catalog_properties.get_mut(name) {
            property.description.clone_from(&bundled.description);
        } else {
            catalog_properties.insert(name.to_string(), bundled.clone());
        }
    }

    for name in [
        "task_name",
        "message",
        "model",
        "reasoning_effort",
        "fork_turns",
    ] {
        let property = catalog_properties
            .get(name)
            .ok_or("spawn_agent schema omits a dispatch parameter")?;
        match &property.schema_type {
            None | Some(JsonSchemaType::Single(JsonSchemaPrimitiveType::String)) => {}
            Some(JsonSchemaType::Multiple(types))
                if types.contains(&JsonSchemaPrimitiveType::String) => {}
            _ => return Err("spawn_agent dispatch parameters must accept strings"),
        }
    }
    Ok(())
}

struct MultiAgentV2ToolOverrides {
    handler: Arc<dyn CoreToolRuntime>,
    namespace: Option<String>,
    description_override: Option<String>,
    parameters_override: Option<JsonSchema>,
}

impl ToolExecutor<ToolInvocation> for MultiAgentV2ToolOverrides {
    fn tool_name(&self) -> ToolName {
        let tool_name = self.handler.tool_name();
        match &self.namespace {
            Some(namespace) => ToolName::namespaced(namespace.clone(), tool_name.name),
            None => tool_name,
        }
    }

    fn spec(&self) -> ToolSpec {
        let mut spec = self.handler.spec();
        if let ToolSpec::Function(tool) = &mut spec {
            if let Some(description) = &self.description_override {
                tool.description.clone_from(description);
            }
            if let Some(parameters) = &self.parameters_override {
                tool.parameters.clone_from(parameters);
            }
        }
        match (&self.namespace, spec) {
            (Some(namespace), ToolSpec::Function(tool)) => {
                ToolSpec::Namespace(ResponsesApiNamespace {
                    name: namespace.clone(),
                    description: MULTI_AGENT_V2_NAMESPACE_DESCRIPTION.to_string(),
                    tools: vec![ResponsesApiNamespaceTool::Function(tool)],
                })
            }
            (_, spec) => spec,
        }
    }

    fn exposure(&self) -> ToolExposure {
        self.handler.exposure()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        self.handler.supports_parallel_tool_calls()
    }

    fn search_info(&self) -> Option<ToolSearchInfo> {
        self.handler.search_info()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        self.handler.handle(invocation)
    }
}

impl CoreToolRuntime for MultiAgentV2ToolOverrides {
    fn wait_until_ready<'a>(&'a self, session: &'a Arc<Session>) -> Option<BoxFuture<'a, ()>> {
        self.handler.wait_until_ready(session)
    }

    fn matches_kind(&self, payload: &crate::tools::context::ToolPayload) -> bool {
        self.handler.matches_kind(payload)
    }

    fn create_diff_consumer(
        &self,
    ) -> Option<Box<dyn crate::tools::registry::ToolArgumentDiffConsumer>> {
        self.handler.create_diff_consumer()
    }
}
