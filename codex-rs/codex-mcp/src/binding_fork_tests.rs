//! Fork: a reused catalog keeps the `readOnlyHint`s of its cached tools
//! (explorer-and-questions spec, R2.9).

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use pretty_assertions::assert_eq;

use crate::McpServerKey;
use crate::binding::McpBinding;
use crate::binding::McpBindingCatalog;
use crate::binding_clients::McpBindingClients;
use crate::connection_manager::McpConnectionSet;
use crate::connection_manager::tests::create_test_tool;

/// A later turn builds a new binding around the retained catalog
/// (`McpConnectionSet::rebind_catalog`), without a new capture that could record the hints.
#[test]
fn binding_of_a_reused_catalog_keeps_read_only_hints() {
    let hints = HashSet::from([(McpServerKey::unscoped("docs"), "peek".to_string())]);
    let catalog = Arc::new(McpBindingCatalog {
        tools: Arc::new([
            create_test_tool("docs", "peek"),
            create_test_tool("docs", "poke"),
        ]),
        calls: HashMap::new(),
        fork_read_only_hints: hints.clone(),
    });
    let config = Arc::new(crate::mcp::tests::test_mcp_config(std::env::temp_dir()));

    for _turn in 0..2 {
        let binding = McpBinding::new(
            Arc::new(McpConnectionSet::empty(/*prefix_mcp_tool_names*/ true)),
            Arc::new(McpBindingClients::default()),
            Arc::clone(&config),
            /*plugins_available*/ false,
            Arc::clone(&catalog),
            /*sources*/ HashMap::new(),
        );

        assert_eq!(binding.fork_cached_read_only_tools(), hints);
    }
}
