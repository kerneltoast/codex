//! Applies the local dispatch contract when catalog role text is composed.
//! Catalog data and explicit configured role instructions stay unchanged.

pub(crate) const DEFAULT_MULTI_AGENT_V2_MODEL_OVERRIDE_USAGE_HINT_TEXT: &str = "Every spawn must specify `model` and `reasoning_effort` for the delegated task. New agents start without parent conversation history by default. Use `fork_turns=\"all\"` only when the worker needs exact prior turns that cannot be reliably supplied in its task message or referenced files; explain that dependency in the message. Full-history forks still require an explicit model and effort.";
pub(crate) const FIXED_MULTI_AGENT_V2_MODEL_USAGE_HINT_TEXT: &str = "Every spawn must specify `model` and `reasoning_effort`. Model overrides are disabled: name the configured child or role model explicitly. New agents start without parent conversation history by default; use `fork_turns=\"all\"` only when exact prior turns are needed and cannot be reliably supplied in the task message or referenced files.";

pub const SUBAGENT_MODEL_ROUTING_GUIDANCE: &str = "Choose each worker's model for its current task, not by repeating the parent model or a previous routing choice. Use the least expensive available model that can meet the task's requirements reliably:\n- Luna: fixed-rule enumeration, extraction, classification, or mechanical edits with a direct check.\n- Terra: visual or UI inspection, focused read-and-explain work, and narrow fixes with clear verification.\n- Sol: substantive implementation, debugging, tests, and research that combines multiple sources.\n- Astra: ambiguous root causes, competing hypotheses, difficult architecture, and independent reviews that require challenging uncertain assumptions.\nUse the available model IDs and supported effort levels. Honor user model choices and configured role restrictions. Split independent parts when that makes the work easier to verify; apply a fixed rule across targets with one script. Do not route routine work to Astra merely because the overall project is difficult.";

// Catalog role text can predate the local dispatch policy. Replace the known
// obsolete clauses before composition; explicit configured instructions remain verbatim.
pub(crate) fn update_catalog_dispatch_guidance(base: &str) -> String {
    base.replace(
        "With `fork_turns=\"all\"` (the default), the child can see the parent’s conversation up to the fork. With `\"none\"`, it starts without that conversation. In either case, the child receives its own role and task.",
        "New agents start without parent conversation history unless you explicitly request a full-history fork with `fork_turns=\"all\"`. In either case, the child receives its own role and task.",
    )
    .replace(
        "You can decide how much context you want to propagate to your sub-agents with the `fork_turns` parameter.",
        "New agents start without parent conversation history unless you explicitly request a full-history fork with `fork_turns=\"all\"`.",
    )
    .replace(
        "All agents in the team, including the agents that you can assign tasks to, are equally intelligent and capable, and have access to the same set of tools.",
        "Agents can use different models suited to their assigned tasks and have access to the same set of tools.",
    )
}
