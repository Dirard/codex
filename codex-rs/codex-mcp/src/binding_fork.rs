//! Fork: which cached tools of a binding are read-only, for read-only explorers
//! (`specs/explorer-and-questions-2026-10-25.md`, R2.9; review 2026-10-27, P2).

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use super::McpBinding;
use crate::McpServerKey;

impl McpBinding {
    /// Keeps the `(server, raw tool name)` pairs that the catalog capture saw annotated
    /// `readOnlyHint: true` on the cached tools of this binding, before it dropped that hint.
    pub(crate) fn fork_with_read_only_hints(
        mut self,
        read_only_hints: HashSet<(McpServerKey, String)>,
    ) -> Self {
        self.fork_read_only_hints = read_only_hints;
        self
    }

    /// `(server, raw tool name)` of the tools this binding took from a catalog cache (no live
    /// client in the binding) that their server's last live `tools/list` annotated
    /// `readOnlyHint: true`.
    ///
    /// A cached catalog carries no annotations, so without this a spawned read-only explorer
    /// would have to start every MCP server before it could show a read-only tool. The hint
    /// only decides what the explorer sees; a call takes the live annotations again.
    ///
    /// The Apps connector cache hands out its tools with their annotations, so the hint of
    /// those tools is the one the capture recorded for exactly the tools of this binding. The
    /// process tool catalog cache drops annotations and keeps the hint next to its catalog.
    pub fn fork_cached_read_only_tools(&self) -> HashSet<(McpServerKey, String)> {
        let mut by_server: HashMap<&McpServerKey, Option<Arc<HashSet<String>>>> = HashMap::new();
        let mut read_only = HashSet::new();
        for tool in self.tools.iter() {
            let key = (tool.server_key().clone(), tool.tool.name.to_string());
            if self.calls.contains_key(&key) {
                continue;
            }
            if self.fork_read_only_hints.contains(&key) {
                read_only.insert(key);
                continue;
            }
            let names = by_server.entry(tool.server_key()).or_insert_with(|| {
                self.connections
                    .fork_cached_read_only_tools(tool.server_key())
            });
            if names.as_ref().is_some_and(|names| names.contains(&key.1)) {
                read_only.insert(key);
            }
        }
        read_only
    }
}
