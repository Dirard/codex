//! Fork: cached `readOnlyHint`s of a server for read-only explorers
//! (`specs/explorer-and-questions-2026-10-25.md`, R2.9; review 2026-10-27, P2).

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use super::McpConnectionSet;
use crate::McpServerKey;
use crate::ToolInfo;
use crate::tool_catalog_cache::fork::read_only_tool_names;

impl McpConnectionSet {
    /// Raw names of `server`'s cached tools that its last live `tools/list` annotated
    /// `readOnlyHint: true`, from the process tool catalog cache.
    /// Only a visibility hint: calls take the annotations of a live connection.
    ///
    /// Apps has no hint here: its connector cache hands out tools with their annotations, so
    /// the binding records the hint of exactly the tools it took ([`CachedReadOnlyHints`]).
    pub(crate) fn fork_cached_read_only_tools(
        &self,
        server: &McpServerKey,
    ) -> Option<Arc<HashSet<String>>> {
        let client = &self.servers.get(server)?.connection.client;
        if client.codex_apps_tools_cache_context.is_some() {
            return None;
        }
        client
            .tool_catalog_cache_context
            .as_ref()?
            .fork_read_only_tool_names()
    }
}

/// The `(server, raw tool name)` pairs of the tools that a binding capture takes from a catalog
/// cache with `readOnlyHint: true`, recorded before the capture drops that hint.
///
/// The Apps connector cache keeps the annotations of the persisted or live listing it serves,
/// and the capture is the only place that knows which of its snapshots a binding took.
#[derive(Debug, Default)]
pub(crate) struct CachedReadOnlyHints(Mutex<HashSet<(McpServerKey, String)>>);

impl CachedReadOnlyHints {
    /// Records the tools of `server` that the cache handed out annotated `readOnlyHint: true`.
    pub(crate) fn record(&self, server: &McpServerKey, tools: &[ToolInfo]) {
        let names = read_only_tool_names(tools);
        if names.is_empty() {
            return;
        }
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(names.iter().map(|name| (server.clone(), name.clone())));
    }

    /// Takes everything recorded so far, for the binding.
    pub(crate) fn take(&self) -> HashSet<(McpServerKey, String)> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}
