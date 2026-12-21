//! Fork: session hooks for tests outside the `session` module.

use codex_protocol::models::BaseInstructionsProvenance;

use super::session::Session;

impl Session {
    /// Fork: lets tests outside this module give a test session model-derived instructions.
    pub(crate) async fn set_base_instructions_provenance_for_test(
        &self,
        provenance: Option<BaseInstructionsProvenance>,
    ) {
        self.state.lock().await.base_instructions_provenance = provenance;
    }

    /// Fork: gives a bare test session a live agent runtime. The fork's `wait_agent` lists
    /// the live agents before it waits (quiet wait, `No active agents`), and without a thread
    /// manager that listing fails with `collab manager unavailable`. Keep the returned
    /// manager alive while the session runs tools.
    pub(crate) fn bind_agent_runtime_for_test(&mut self) -> crate::ThreadManager {
        let manager = crate::ThreadManager::with_models_provider_for_tests(
            codex_login::CodexAuth::from_api_key("dummy"),
            codex_model_provider_info::built_in_model_providers(/*openai_base_url*/ None)["openai"]
                .clone(),
        );
        let control = manager.agent_control();
        self.services.local_agent_runtime = control.runtime.clone();
        self.services.agent_control = std::sync::Arc::new(control);
        manager
    }

    /// Records token usage as a model response would.
    pub(crate) async fn fork_set_token_info_for_test(
        &self,
        info: codex_protocol::protocol::TokenUsageInfo,
    ) {
        self.state.lock().await.set_token_info(Some(info));
    }
}
