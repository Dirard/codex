pub const SUMMARIZATION_PROMPT: &str = include_str!("../templates/compact/prompt.md");
pub const SUMMARY_PREFIX: &str = include_str!("../templates/compact/summary_prefix.md");
/// Fork: the prefix that saved sessions carry, kept only to recognize their summaries.
pub const LEGACY_SUMMARY_PREFIX: &str =
    include_str!("../templates/compact/summary_prefix_legacy.md");
