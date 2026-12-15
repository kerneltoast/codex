pub const SUMMARIZATION_PROMPT: &str = include_str!("../templates/compact/handoff.md");
pub const SUMMARY_REUSE_PROMPT: &str = include_str!("../templates/compact/reuse.md");
pub const SUMMARY_ID_PROMPT: &str = include_str!("../templates/compact/ids.md");
pub const SUMMARY_SOURCES_PROMPT: &str = include_str!("../templates/compact/sources.md");
pub const SUMMARY_QUOTATION_NOTE: &str =
    concat!(include_str!("../templates/compact/quoted_handoff.md"), "\n");
pub const SUMMARY_PREFIX: &str = include_str!("../templates/compact/handoff_prefix.md");
pub const LEGACY_SUMMARY_PREFIX: &str =
    include_str!("../templates/compact/legacy_summary_prefix.md");
