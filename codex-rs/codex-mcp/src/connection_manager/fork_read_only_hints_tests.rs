//! Fork: the `readOnlyHint`s of the tools a binding takes from a catalog cache, for read-only
//! explorers (explorer-and-questions spec, R2.9; review 2026-10-27, P2).

use std::path::Path;

use pretty_assertions::assert_eq;
use rmcp::model::ToolAnnotations;

use super::*;

const READ_ONLY_TOOL: &str = "search_docs";

fn annotated_tool(server: &str, name: &str, read_only_hint: Option<bool>) -> ToolInfo {
    let mut tool = create_test_tool(server, name);
    tool.tool.annotations =
        read_only_hint.map(|read_only| ToolAnnotations::new().read_only(read_only));
    tool
}

/// One tool annotated read-only, one annotated writing and one without annotations.
fn apps_tools() -> Vec<ToolInfo> {
    vec![
        annotated_tool(CODEX_APPS_MCP_SERVER_NAME, READ_ONLY_TOOL, Some(true)),
        annotated_tool(CODEX_APPS_MCP_SERVER_NAME, "send_email", Some(false)),
        annotated_tool(
            CODEX_APPS_MCP_SERVER_NAME,
            "list_events",
            /*read_only_hint*/ None,
        ),
    ]
}

/// The Apps cache context of a client before it initializes. A client publishes its listings
/// through a context refined by the initialize result (`with_live_scope`), never through this
/// one, so this context never sees a live listing of its own scope.
fn apps_cache_context(codex_home: &Path) -> ConnectorRuntimeContext<ToolInfo> {
    create_codex_apps_tools_cache_context(
        codex_home.to_path_buf(),
        Some("account-one"),
        Some("user-one"),
    )
    .with_live_scope("transport".to_string())
}

/// Publishes (and persists) [`apps_tools`] the way an initialized Apps client does.
fn publish_for_initialized_scope(context: &ConnectorRuntimeContext<ToolInfo>) {
    store_current_tools(
        &context.clone().with_live_scope("initialize".to_string()),
        apps_tools(),
    );
}

/// A client whose startup has not finished, so its catalog can only come from a cache.
async fn pending_client() -> AsyncManagedClient {
    let mut client = create_ready_async_managed_client(Vec::new()).await;
    client.client = futures::future::pending().boxed().shared();
    client.startup_complete.store(false, Ordering::Release);
    client
}

async fn pending_apps_client(context: ConnectorRuntimeContext<ToolInfo>) -> AsyncManagedClient {
    let mut client = pending_client().await;
    client.is_codex_apps_mcp_server = true;
    client.codex_apps_tools_cache_context = Some(context);
    client
}

fn connection_set(name: &str, client: AsyncManagedClient) -> Arc<McpConnectionSet> {
    let mut manager = McpConnectionSet::empty(/*prefix_mcp_tool_names*/ true);
    manager.insert_test_client(name, client);
    Arc::new(manager)
}

fn tool_names(binding: &McpBinding) -> HashSet<String> {
    binding
        .tools()
        .iter()
        .map(|tool| tool.tool.name.to_string())
        .collect()
}

fn hint(server: &str, tool: &str) -> HashSet<(McpServerKey, String)> {
    HashSet::from([(McpServerKey::unscoped(server), tool.to_string())])
}

/// Checks that `binding` took the Apps tools from the cache (their `readOnlyHint` is gone) and
/// that its hint names exactly the tool the cached listing annotated `readOnlyHint: true`.
fn assert_cached_apps_hints(binding: &McpBinding) {
    assert_eq!(
        tool_names(binding),
        HashSet::from([
            READ_ONLY_TOOL.to_string(),
            "send_email".to_string(),
            "list_events".to_string(),
        ])
    );
    assert!(
        binding.tools().iter().all(|tool| tool
            .tool
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.read_only_hint)
            .is_none()),
        "a binding without a live client must not carry cached annotations"
    );
    assert!(
        binding
            .prepare_call(
                &McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME),
                READ_ONLY_TOOL
            )
            .is_none(),
        "the tools must come from the cache, not from a live client"
    );
    assert_eq!(
        binding.fork_cached_read_only_tools(),
        hint(CODEX_APPS_MCP_SERVER_NAME, READ_ONLY_TOOL)
    );
}

/// A new process reads the Apps catalog that an earlier process persisted, and its Apps client
/// is still starting: the explorer still sees the tools annotated read-only, and only those.
#[tokio::test]
async fn cached_apps_binding_keeps_read_only_hints_of_persisted_catalog() {
    let codex_home = tempdir().expect("tempdir");
    // Each context comes from its own runtime manager, so the reader's entry starts from disk.
    publish_for_initialized_scope(&apps_cache_context(codex_home.path()));
    let manager = connection_set(
        CODEX_APPS_MCP_SERVER_NAME,
        pending_apps_client(apps_cache_context(codex_home.path())).await,
    );

    assert_cached_apps_hints(&capture_binding(&manager).await);
}

/// The live listing of this process was published for the initialized scope, which the
/// pre-initialize context of the client does not see as its own; the binding serves it from
/// the cache while startup is pending and keeps its read-only hints.
#[tokio::test]
async fn cached_apps_binding_keeps_read_only_hints_of_listing_published_for_initialized_scope() {
    let codex_home = tempdir().expect("tempdir");
    let context = apps_cache_context(codex_home.path());
    publish_for_initialized_scope(&context);
    let manager = connection_set(
        CODEX_APPS_MCP_SERVER_NAME,
        pending_apps_client(context).await,
    );

    assert_cached_apps_hints(&capture_binding(&manager).await);
}

/// A live Apps client keeps the live annotations in the binding and needs no cached hint.
#[tokio::test]
async fn live_apps_binding_keeps_live_annotations_without_cached_hints() {
    let codex_home = tempdir().expect("tempdir");
    let context = apps_cache_context(codex_home.path());
    publish_for_initialized_scope(&context);
    let mut client = create_ready_async_managed_client(apps_tools()).await;
    client.is_codex_apps_mcp_server = true;
    client.codex_apps_tools_cache_context = Some(context);
    assert!(client.client().await.is_ok());
    let manager = connection_set(CODEX_APPS_MCP_SERVER_NAME, client);

    let binding = capture_binding(&manager).await;

    let read_only = binding
        .tool_info(
            &McpServerKey::unscoped(CODEX_APPS_MCP_SERVER_NAME),
            READ_ONLY_TOOL,
        )
        .expect("live read-only tool")
        .tool
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.read_only_hint);
    assert_eq!(read_only, Some(true));
    assert!(binding.fork_cached_read_only_tools().is_empty());
}

/// A server served from the process tool catalog cache, whose tools carry no annotations,
/// still takes its hint from that cache.
#[tokio::test]
async fn cached_process_catalog_binding_keeps_read_only_hints() {
    let runtime_context = McpRuntimeContext::new(
        Arc::new(environment_manager_without_environments()),
        std::env::temp_dir(),
    );
    let server_config: McpServerConfig =
        serde_json::from_value(serde_json::json!({ "command": "docs-mcp" }))
            .expect("docs MCP server configuration");
    let cache_context = McpToolCatalogCache::default()
        .context(
            "docs",
            &server_config,
            &runtime_context,
            /*resolved_environment*/ None,
            (
                &ElicitationCapability::default(),
                &ClientMcpExtensions::default(),
            ),
            /*connection_identity*/ None,
        )
        .expect("stdio servers are cacheable");
    cache_context.publish_if_newest(
        cache_context.begin_fetch(),
        &[
            annotated_tool("docs", "peek", Some(true)),
            annotated_tool("docs", "poke", Some(false)),
        ],
        /*meta*/ None,
    );
    let mut client = pending_client().await;
    client.tool_catalog_cache_context = Some(cache_context);
    let manager = connection_set("docs", client);

    let binding = capture_binding(&manager).await;

    assert_eq!(
        tool_names(&binding),
        HashSet::from(["peek".to_string(), "poke".to_string()])
    );
    assert_eq!(binding.fork_cached_read_only_tools(), hint("docs", "peek"));
}
