use super::ThreadEvictionOutcome;
use super::ThreadEvictionPolicy;
use super::V2ResidencySlot;
use crate::StartThreadOptions;
use crate::ThreadManager;
use crate::agent::LocalAgentControl;
use crate::agent::types::AgentMetadata;
use crate::codex_thread::CodexThread;
use crate::config::Config;
use crate::config::test_config;
use crate::session::SUBMISSION_CHANNEL_CAPACITY;
use crate::thread_manager::ThreadManagerState;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use pretty_assertions::assert_eq;
use std::sync::Arc;

#[tokio::test]
async fn residency_slot_reservation_unloads_oldest_idle_v2_agent() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    config.multi_agent_v2.max_concurrent_threads_per_session = 2;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let membership = control.runtime.admit_start().expect("admit residency work");

    let first_slot = control
        .reserve_v2_residency_slot(&state, &config, &membership, ThreadId::new())
        .await
        .expect("first resident slot");
    let first =
        spawn_v2_subagent(&control, &state, config.clone(), root.thread_id, first_slot).await;
    mark_thread_completed(first.thread.as_ref()).await;

    // Public message submission must honor the same eviction gate as MAv2 sends.
    let eviction_gate = Arc::clone(&first.thread.residency_gate).write_owned().await;
    let communication = InterAgentCommunication::new(
        AgentPath::root(),
        AgentPath::try_from("/root/worker_1").unwrap(),
        Vec::new(),
        "queued notice".into(),
        /*trigger_turn*/ false,
    );
    let delivery = first.thread.submit(Op::InterAgentCommunication {
        communication: communication.clone(),
        start_options: Default::default(),
    });
    let injected = (0..=SUBMISSION_CHANNEL_CAPACITY)
        .map(|index| {
            let mut message = communication.clone();
            message.content = format!("injected notice {index}");
            message
        })
        .collect::<Vec<_>>();
    let injection = first.thread.inject_response_items(
        injected
            .iter()
            .map(InterAgentCommunication::to_model_input_item)
            .collect(),
    );
    tokio::pin!(delivery);
    tokio::pin!(injection);
    assert!(futures::poll!(delivery.as_mut()).is_pending());
    assert!(futures::poll!(injection.as_mut()).is_pending());
    drop(eviction_gate);
    delivery.await.expect("submit after eviction gate releases");
    // Drain each accepted prefix while the batch yields, then attempt capacity eviction.
    loop {
        tokio::task::yield_now().await;
        tokio::task::consume_budget().await;
        if let std::task::Poll::Ready(result) = futures::poll!(injection.as_mut()) {
            result.expect("inject after eviction gate releases");
            break;
        }
        first
            .thread
            .update_thread_settings(ThreadSettingsOverrides::default())
            .await
            .expect("dispatch the accepted prefix");
        assert_eq!(
            state
                .try_evict_v2_thread(
                    Arc::clone(&first.thread),
                    &membership,
                    ThreadEvictionPolicy::Standard
                )
                .await
                .unwrap(),
            ThreadEvictionOutcome::Busy,
        );
    }
    first
        .thread
        .update_thread_settings(ThreadSettingsOverrides::default())
        .await
        .expect("dispatch queued notice before eviction");

    // Passive progress observers must not cause the session to discard a running
    // hook. Explicit capacity pressure below still uses the standard eviction policy.
    first
        .thread
        .session
        .hooks()
        .schedule_async_task(std::future::pending());
    assert_eq!(
        manager
            .try_evict_v2_thread_with_policy(
                Arc::clone(&first.thread),
                ThreadEvictionPolicy::PreserveSessionState,
            )
            .await
            .unwrap(),
        ThreadEvictionOutcome::Busy,
    );

    let second_slot = control
        .reserve_v2_residency_slot(&state, &config, &membership, ThreadId::new())
        .await
        .expect("second resident slot should evict the first idle agent");
    match manager.get_thread(first.thread_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, first.thread_id),
            _ => panic!("expected evicted thread to be missing, got {err:?}"),
        },
        Ok(_) => panic!("expected evicted thread to be missing"),
    }
    // A wake that began before eviction can still be looking up its routing options.
    let queue = &first.thread.session.input_queue;
    assert!(queue.pending_wake_options().is_none());
    let retained = first
        .thread
        .session
        .services
        .local_agent_runtime
        .mailboxes
        .take(first.thread_id, |_| true);
    let expected = std::iter::once(communication)
        .chain(injected)
        .map(Into::into)
        .collect::<Vec<_>>();
    assert_eq!(retained, expected);
    let second = spawn_v2_subagent(&control, &state, config, root.thread_id, second_slot).await;

    assert!(manager.get_thread(root.thread_id).await.is_ok());
    assert!(manager.get_thread(second.thread_id).await.is_ok());
}

#[tokio::test]
async fn interrupted_v2_agent_is_lost_after_residency_eviction() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    config.multi_agent_v2.max_concurrent_threads_per_session = 2;
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let membership = control.runtime.admit_start().expect("admit residency work");

    let first_slot = control
        .reserve_v2_residency_slot(&state, &config, &membership, ThreadId::new())
        .await
        .expect("first resident slot");
    let first =
        spawn_v2_subagent(&control, &state, config.clone(), root.thread_id, first_slot).await;
    mark_thread_interrupted(first.thread.as_ref()).await;

    let second_slot = control
        .reserve_v2_residency_slot(&state, &config, &membership, ThreadId::new())
        .await
        .expect("second resident slot should evict the first interrupted idle agent");
    match manager.get_thread(first.thread_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, first.thread_id),
            _ => panic!("expected evicted thread to be missing, got {err:?}"),
        },
        Ok(_) => panic!("expected evicted thread to be missing"),
    }
    let second = spawn_v2_subagent(
        &control,
        &state,
        config.clone(),
        root.thread_id,
        second_slot,
    )
    .await;
    mark_thread_completed(second.thread.as_ref()).await;

    let err = control
        .ensure_v2_agent_loaded(config, first.thread_id, /*parent*/ None)
        .await
        .expect_err("evicted interrupted agent should stay lost");
    match err.details() {
        CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, first.thread_id),
        _ => panic!("expected ThreadNotFound, got {err:?}"),
    }

    assert!(manager.get_thread(root.thread_id).await.is_ok());
    assert!(manager.get_thread(second.thread_id).await.is_ok());
    match manager.get_thread(first.thread_id).await {
        Err(err) => match err.details() {
            CodexErrorDetails::ThreadNotFound(thread_id) => assert_eq!(*thread_id, first.thread_id),
            _ => panic!("expected evicted thread to be missing, got {err:?}"),
        },
        Ok(_) => panic!("expected evicted thread to be missing"),
    }
}

#[tokio::test]
async fn grandchild_result_is_retained_for_evicted_parent() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let membership = control.runtime.admit_start().expect("admit residency work");

    let worker_path = AgentPath::root().join("worker").expect("worker path");
    let tester_path = worker_path.join("tester").expect("tester path");
    let worker = spawn_thread_spawn_agent(
        &control,
        &state,
        config.clone(),
        root.thread_id,
        worker_path.clone(),
        /*depth*/ 1,
    )
    .await;
    let tester = spawn_thread_spawn_agent(
        &control,
        &state,
        config,
        worker.thread_id,
        tester_path.clone(),
        /*depth*/ 2,
    )
    .await;

    mark_thread_completed(worker.thread.as_ref()).await;
    let outcome = state
        .try_evict_v2_thread(
            Arc::clone(&worker.thread),
            &membership,
            crate::ThreadEvictionPolicy::Standard,
        )
        .await
        .expect("evict idle worker");
    assert!(matches!(outcome, ThreadEvictionOutcome::Evicted));
    assert!(manager.get_thread(worker.thread_id).await.is_err());

    mark_thread_completed(tester.thread.as_ref()).await;

    let retained = control.runtime.mailboxes.take(worker.thread_id, |_| true);
    let [mail] = retained.as_slice() else {
        panic!("expected one retained result for the evicted worker, got {retained:?}");
    };
    assert_eq!(mail.author, tester_path);
    assert_eq!(mail.recipient, worker_path);
    assert!(!mail.trigger_turn);
}

/// Fork: a V2 agent with a queued notification that would start its turn stays resident.
#[tokio::test]
async fn queued_background_terminal_notification_blocks_eviction() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let membership = control.runtime.admit_start().expect("admit residency work");
    let worker = spawn_thread_spawn_agent(
        &control,
        &state,
        config,
        root.thread_id,
        AgentPath::root().join("worker").expect("worker path"),
        /*depth*/ 1,
    )
    .await;
    mark_thread_completed(worker.thread.as_ref()).await;
    worker
        .thread
        .session
        .input_queue
        .enqueue_background_notification(/*key*/ None, Some(1000), /*wakes*/ true, |_| {
            crate::context::ContextualUserFragment::into(
                crate::context::BackgroundTerminalNotification::new("exited"),
            )
        })
        .await;

    let outcome = state
        .try_evict_v2_thread(
            Arc::clone(&worker.thread),
            &membership,
            crate::ThreadEvictionPolicy::Standard,
        )
        .await
        .expect("try to evict worker");
    assert_eq!(outcome, ThreadEvictionOutcome::Busy);
    assert!(manager.get_thread(worker.thread_id).await.is_ok());

    // Once the notification is consumed the idle worker can be unloaded again.
    worker.thread.session.input_queue.fork_drain_queued_input();
    let outcome = state
        .try_evict_v2_thread(
            Arc::clone(&worker.thread),
            &membership,
            crate::ThreadEvictionPolicy::Standard,
        )
        .await
        .expect("evict idle worker");
    assert_eq!(outcome, ThreadEvictionOutcome::Evicted);
}

/// Fork (scheduled wakeups R6.3): an idle V2 agent with a pending wakeup stays resident; once
/// the beacon is clear it can be unloaded.
#[tokio::test]
async fn pending_wakeup_blocks_eviction() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let membership = control.runtime.admit_start().expect("admit residency work");
    let worker = spawn_thread_spawn_agent(
        &control,
        &state,
        config,
        root.thread_id,
        AgentPath::root().join("ci_watch").expect("worker path"),
        /*depth*/ 1,
    )
    .await;
    mark_thread_completed(worker.thread.as_ref()).await;
    let beacon = worker
        .thread
        .thread_extension_data()
        .get_or_init::<crate::fork_wakeup::WakeupBeacon>(Default::default);
    beacon.set(Some(crate::fork_wakeup::PendingWakeupView {
        due_at: chrono::Utc::now() + chrono::Duration::minutes(5),
        loop_iteration: None,
    }));

    let outcome = state
        .try_evict_v2_thread(
            Arc::clone(&worker.thread),
            &membership,
            crate::ThreadEvictionPolicy::Standard,
        )
        .await
        .expect("try to evict worker");
    assert_eq!(outcome, ThreadEvictionOutcome::Busy);
    assert!(manager.get_thread(worker.thread_id).await.is_ok());

    beacon.set(None);
    let outcome = state
        .try_evict_v2_thread(
            Arc::clone(&worker.thread),
            &membership,
            crate::ThreadEvictionPolicy::Standard,
        )
        .await
        .expect("evict idle worker");
    assert_eq!(outcome, ThreadEvictionOutcome::Evicted);
}

/// Fork (R3.6): a notification that never starts a turn does not keep its agent resident;
/// the shutdown records it in the agent's history (R2.5).
#[tokio::test]
async fn passive_background_terminal_notification_does_not_block_eviction() {
    let mut config = test_config().await;
    let _ = config.features.enable(Feature::MultiAgentV2);
    let temp_home = tempfile::tempdir().expect("create temp home");
    config.codex_home = temp_home.path().to_path_buf().try_into().unwrap();
    config.cwd = temp_home.path().to_path_buf().try_into().unwrap();
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        config.codex_home.to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let root = manager
        .start_thread(StartThreadOptions::new(config.clone()))
        .await
        .expect("start root thread");
    let control = manager.agent_control();
    let state = control
        .runtime
        .upgrade()
        .expect("thread manager should be live");
    let membership = control.runtime.admit_start().expect("admit residency work");
    let worker = spawn_thread_spawn_agent(
        &control,
        &state,
        config,
        root.thread_id,
        AgentPath::root().join("worker").expect("worker path"),
        /*depth*/ 1,
    )
    .await;
    mark_thread_completed(worker.thread.as_ref()).await;
    worker
        .thread
        .session
        .input_queue
        .enqueue_background_notification(/*key*/ None, Some(1000), /*wakes*/ false, |_| {
            crate::context::ContextualUserFragment::into(
                crate::context::BackgroundTerminalNotification::new(
                    "terminated at the user's request",
                ),
            )
        })
        .await;

    let outcome = state
        .try_evict_v2_thread(
            Arc::clone(&worker.thread),
            &membership,
            crate::ThreadEvictionPolicy::Standard,
        )
        .await
        .expect("evict worker");
    assert_eq!(outcome, ThreadEvictionOutcome::Evicted);
    let history = worker.thread.session.clone_history().await;
    assert_eq!(
        history
            .raw_items()
            .filter(
                |item| crate::context::BackgroundTerminalNotification::is_notification_item(item)
            )
            .count(),
        1
    );
}

async fn spawn_v2_subagent(
    control: &LocalAgentControl,
    state: &Arc<ThreadManagerState>,
    config: Config,
    parent_thread_id: ThreadId,
    slot: V2ResidencySlot,
) -> crate::thread_manager::NewThread {
    let worker = state
        .spawn_child_thread(
            crate::thread_manager::StartThreadOptions {
                session_source: Some(SessionSource::SubAgent(SubAgentSource::Other(
                    "worker".to_string(),
                ))),
                thread_source: Some(ThreadSource::Subagent),
                reserved_thread_id: Some(slot.thread_id),
                ..crate::thread_manager::StartThreadOptions::new(config)
            },
            control.clone(),
            Some(parent_thread_id),
            /*inherited_exec_policy*/ None,
            /*spawn_service_tier*/ None,
        )
        .await
        .expect("spawn v2 subagent");
    slot.commit();
    worker
}

async fn spawn_thread_spawn_agent(
    control: &LocalAgentControl,
    state: &Arc<ThreadManagerState>,
    config: Config,
    parent_thread_id: ThreadId,
    agent_path: AgentPath,
    depth: i32,
) -> crate::thread_manager::NewThread {
    let reservation = control
        .runtime
        .registry
        .reserve_spawn_slot(/*max_threads*/ None)
        .expect("reserve spawn slot");
    let agent = state
        .spawn_child_thread(
            crate::thread_manager::StartThreadOptions {
                session_source: Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    parent_thread_id,
                    depth,
                    agent_path: Some(agent_path.clone()),
                    agent_nickname: None,
                    agent_role: None,
                })),
                thread_source: Some(ThreadSource::Subagent),
                ..crate::thread_manager::StartThreadOptions::new(config)
            },
            control.clone(),
            Some(parent_thread_id),
            /*inherited_exec_policy*/ None,
            /*spawn_service_tier*/ None,
        )
        .await
        .expect("spawn thread-spawn agent");
    // Register the agent as the spawn tool does, so routing knows it after eviction.
    reservation.commit(AgentMetadata {
        agent_id: Some(agent.thread_id),
        agent_path: Some(agent_path),
        ..Default::default()
    });
    agent
}

async fn mark_thread_completed(thread: &CodexThread) {
    let turn = thread.session.new_default_turn().await;
    thread
        .session
        .send_event(
            turn.as_ref(),
            EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: turn.sub_id.clone(),
                client_turn_id: None,
                started_at: None,
                last_agent_message: Some("done".to_string()),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: None,
            }),
        )
        .await;
    clear_active_turn(thread).await;
}

async fn mark_thread_interrupted(thread: &CodexThread) {
    let turn = thread.session.new_default_turn().await;
    thread
        .session
        .send_event(
            turn.as_ref(),
            EventMsg::TurnAborted(TurnAbortedEvent {
                root_turn_id: None,
                turn_id: Some(turn.sub_id.clone()),
                client_turn_id: None,
                started_at: None,
                reason: TurnAbortReason::Interrupted,
                error: None,
                completed_at: None,
                duration_ms: None,
            }),
        )
        .await;
    clear_active_turn(thread).await;
}

async fn clear_active_turn(thread: &CodexThread) {
    // The fixture has no task runner to clear the turn after the terminal event.
    *thread.session.active_turn.lock().await = None;
}
