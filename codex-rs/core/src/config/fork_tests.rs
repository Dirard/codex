use super::*;
use crate::config::Config;
use crate::config::ConfigOverrides;
use codex_config::config_toml::WorkflowsToml;
use core_test_support::TempDirExt;
use pretty_assertions::assert_eq;

async fn load_overshoot(overshoot: f64) -> std::io::Result<Config> {
    let codex_home = tempfile::tempdir()?;
    Config::load_from_base_config_with_overrides(
        ConfigToml {
            workflows: Some(Box::new(WorkflowsToml {
                budget_hard_overshoot: Some(overshoot),
                ..Default::default()
            })),
            ..Default::default()
        },
        ConfigOverrides::default(),
        codex_home.abs(),
    )
    .await
}

/// R5.4: `budget_hard_overshoot` below 1.0 counts as 1.0, values up to 100 are kept, and a
/// larger or non-finite value is a configuration error instead of a silent cap.
#[tokio::test]
async fn budget_hard_overshoot_above_the_limit_is_rejected() -> anyhow::Result<()> {
    for (overshoot, resolved) in [(0.5, 1.0), (1.2, 1.2), (100.0, 100.0)] {
        let config = load_overshoot(overshoot).await?;
        assert_eq!(config.workflows.budget_hard_overshoot, resolved);
    }
    for overshoot in [150.0, f64::INFINITY, f64::NAN] {
        let error = load_overshoot(overshoot)
            .await
            .expect_err("an overshoot above 100 is rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(
            error
                .to_string()
                .contains("workflows.budget_hard_overshoot must be a number from 1.0 to 100"),
            "{error}"
        );
    }
    Ok(())
}

/// Workflows ultra mode: `[workflows] ultra_mode` is on by default, also with a
/// `[workflows]` table that does not name it, and `false` turns it off.
#[tokio::test]
async fn workflows_ultra_mode_defaults_to_true() -> anyhow::Result<()> {
    assert!(WorkflowsConfig::default().ultra_mode);
    for (workflows, expected) in [
        (None, true),
        (Some(WorkflowsToml::default()), true),
        (
            Some(WorkflowsToml {
                ultra_mode: Some(false),
                ..Default::default()
            }),
            false,
        ),
    ] {
        let codex_home = tempfile::tempdir()?;
        let config = Config::load_from_base_config_with_overrides(
            ConfigToml {
                workflows: workflows.map(Box::new),
                ..Default::default()
            },
            ConfigOverrides::default(),
            codex_home.abs(),
        )
        .await?;
        assert_eq!(config.workflows.ultra_mode, expected);
    }
    Ok(())
}

const EXEC_EXIT_NOTIFICATIONS_TABLE: &str = "[features.exec_exit_notifications]\nenabled = false\nexec_wait_timeout_ms = 1500\noutput_watch_quiet_ms = 2500\noutput_watch_first_match_ms = 3500\n";

/// Fork-features-experimental R2.2: a boolean toggle of `exec_exit_notifications` (`--enable`,
/// `-c`, a boolean in a higher layer, `/experimental`) sets only `enabled` of its table and keeps
/// `exec_wait_timeout_ms` and the output watch windows. Red without the structured feature path.
#[tokio::test]
async fn exec_exit_notifications_table_survives_boolean_toggles() -> anyhow::Result<()> {
    assert!(codex_config::is_structured_feature_path(&[
        "features",
        "exec_exit_notifications"
    ]));
    let home = tempfile::tempdir()?;
    std::fs::write(
        home.path().join("config.toml"),
        EXEC_EXIT_NOTIFICATIONS_TABLE,
    )?;
    let config = crate::config::ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .cli_overrides(vec![(
            "features.exec_exit_notifications".to_string(),
            toml::Value::Boolean(true),
        )])
        .fallback_cwd(Some(home.path().to_path_buf()))
        .build()
        .await?;
    assert!(config.features.enabled(Feature::ExecExitNotifications));
    assert_eq!(
        *config.exec_exit_notifications,
        ExecExitNotificationsConfig {
            exec_wait_timeout_ms: 1500,
            output_watch_quiet_ms: 2500,
            output_watch_first_match_ms: 3500,
        }
    );
    Ok(())
}

/// Fork-features-experimental R2.2: turning `exec_exit_notifications` on and off with
/// `codex features enable/disable` writes only `enabled` and keeps the settings; toggling
/// `workflows` leaves its top-level `[workflows]` table alone. Fork-features-default-on R2.4,
/// R2.5: `workflows` is on by default, so both directions write the value explicitly.
#[test]
fn feature_toggles_keep_the_settings_tables() -> anyhow::Result<()> {
    let table_at = |text: &str, path: &[&str]| {
        path.iter().try_fold(
            toml::from_str::<toml::Value>(text).expect("parse config.toml"),
            |value, key| value.get(key).cloned(),
        )
    };
    let home = tempfile::tempdir()?;
    let config_path = home.path().join("config.toml");
    let workflows = "[workflows]\nmax_active_runs = 5\n";
    std::fs::write(
        &config_path,
        format!("{EXEC_EXIT_NOTIFICATIONS_TABLE}\n{workflows}"),
    )?;
    let settings = |enabled: bool| {
        EXEC_EXIT_NOTIFICATIONS_TABLE.replace("enabled = false", &format!("enabled = {enabled}"))
    };
    for enabled in [true, false] {
        crate::config::edit::ConfigEditsBuilder::new(home.path())
            .set_feature_enabled("exec_exit_notifications", enabled)
            .set_feature_enabled("workflows", enabled)
            .apply_blocking()?;
        let written = std::fs::read_to_string(&config_path)?;
        let path = ["features", "exec_exit_notifications"];
        assert_eq!(
            table_at(&written, &path),
            table_at(&settings(enabled), &path),
            "{written}"
        );
        assert_eq!(
            table_at(&written, &["workflows"]),
            table_at(workflows, &["workflows"]),
            "{written}"
        );
        assert_eq!(
            table_at(&written, &["features", "workflows"]),
            Some(toml::Value::Boolean(enabled)),
            "{written}"
        );
    }
    Ok(())
}

/// Scheduled-wakeups R1.1, R1.5: defaults apply without a table and with a table that only sets
/// `enabled`; a table with settings survives a boolean toggle; each value outside its range is
/// a configuration error that names the key and the range.
#[tokio::test]
async fn scheduled_wakeups_settings_resolve_and_reject_out_of_range_values() -> anyhow::Result<()> {
    use codex_features::ScheduledWakeupsConfigToml;

    let resolve = |config: ScheduledWakeupsConfigToml| {
        let mut features = FeaturesToml::default();
        features.scheduled_wakeups = Some(FeatureToml::Config(config));
        ScheduledWakeupsConfig::from_features_toml(Some(&features))
    };
    assert_eq!(
        ScheduledWakeupsConfig::from_features_toml(None)?,
        ScheduledWakeupsConfig {
            min_delay_seconds: 60,
            max_delay_seconds: 3600,
            max_wakeups: 50,
            max_duration_minutes: 720,
            exec_wait_timeout_ms: 3_600_000,
        }
    );
    assert_eq!(
        resolve(ScheduledWakeupsConfigToml {
            enabled: Some(true),
            ..Default::default()
        })?,
        ScheduledWakeupsConfig::default()
    );
    for (config, key, range) in [
        (
            ScheduledWakeupsConfigToml {
                min_delay_seconds: Some(0),
                ..Default::default()
            },
            "min_delay_seconds",
            "from 1 to max_delay_seconds (3600)",
        ),
        (
            ScheduledWakeupsConfigToml {
                min_delay_seconds: Some(120),
                max_delay_seconds: Some(60),
                ..Default::default()
            },
            "min_delay_seconds",
            "from 1 to max_delay_seconds (60)",
        ),
        (
            ScheduledWakeupsConfigToml {
                max_delay_seconds: Some(86_401),
                ..Default::default()
            },
            "max_delay_seconds",
            "from min_delay_seconds (60) to 86400",
        ),
        (
            ScheduledWakeupsConfigToml {
                max_wakeups: Some(0),
                ..Default::default()
            },
            "max_wakeups",
            "from 1 to 1000",
        ),
        (
            ScheduledWakeupsConfigToml {
                max_wakeups: Some(1001),
                ..Default::default()
            },
            "max_wakeups",
            "from 1 to 1000",
        ),
        (
            ScheduledWakeupsConfigToml {
                max_duration_minutes: Some(10_081),
                ..Default::default()
            },
            "max_duration_minutes",
            "from 1 to 10080",
        ),
        (
            ScheduledWakeupsConfigToml {
                exec_wait_timeout_ms: Some(999),
                ..Default::default()
            },
            "exec_wait_timeout_ms",
            "at least 1000",
        ),
    ] {
        let error = resolve(config).expect_err("an out-of-range value is rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(
            error.to_string(),
            format!("features.scheduled_wakeups.{key} must be {range}")
        );
    }

    let home = tempfile::tempdir()?;
    std::fs::write(
        home.path().join("config.toml"),
        "[features.scheduled_wakeups]\nenabled = false\nmin_delay_seconds = 5\n",
    )?;
    let config = crate::config::ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .cli_overrides(vec![(
            "features.scheduled_wakeups".to_string(),
            toml::Value::Boolean(true),
        )])
        .fallback_cwd(Some(home.path().to_path_buf()))
        .build()
        .await?;
    assert!(config.features.enabled(Feature::ScheduledWakeups));
    assert_eq!(config.scheduled_wakeups.min_delay_seconds, 5);
    Ok(())
}

/// Loads `config.toml` with `text` and the CLI overrides `overrides` from a fresh home.
async fn load_config_toml(
    text: &str,
    overrides: Vec<(String, toml::Value)>,
) -> std::io::Result<Config> {
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join("config.toml"), text)?;
    crate::config::ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .cli_overrides(overrides)
        .fallback_cwd(Some(home.path().to_path_buf()))
        .build()
        .await
}

/// Tool-output-spill R6.2, R6.3: the limits default to 8 MiB per file, 256 MiB per thread,
/// 2 GiB in all and 7 days; configured values are kept, and each limit below its minimum is a
/// configuration error that names its key.
#[tokio::test]
async fn tool_output_spill_limits_resolve_and_reject_small_values() -> anyhow::Result<()> {
    let config = load_config_toml("", Vec::new()).await?;
    assert!(!config.features.enabled(Feature::ToolOutputSpill));
    assert_eq!(
        *config.tool_output_spill,
        ToolOutputSpillConfig {
            max_file_bytes: 8 * 1024 * 1024,
            max_thread_bytes: 256 * 1024 * 1024,
            max_total_bytes: 2 * 1024 * 1024 * 1024,
            max_age_days: 7,
        }
    );

    let config = load_config_toml(
        "[features.tool_output_spill]\nenabled = true\nmax_file_bytes = 65536\nmax_thread_bytes = 131072\nmax_total_bytes = 262144\nmax_age_days = 2\n",
        Vec::new(),
    )
    .await?;
    assert!(config.features.enabled(Feature::ToolOutputSpill));
    assert_eq!(
        *config.tool_output_spill,
        ToolOutputSpillConfig {
            max_file_bytes: 65_536,
            max_thread_bytes: 131_072,
            max_total_bytes: 262_144,
            max_age_days: 2,
        }
    );

    for (table, message) in [
        (
            "max_file_bytes = 65535",
            "features.tool_output_spill.max_file_bytes must be at least 65536",
        ),
        (
            "max_file_bytes = 131072\nmax_thread_bytes = 65536",
            "features.tool_output_spill.max_thread_bytes must be at least max_file_bytes (131072)",
        ),
        (
            "max_thread_bytes = 9000000\nmax_total_bytes = 8388608",
            "features.tool_output_spill.max_total_bytes must be at least max_thread_bytes (9000000)",
        ),
        (
            "max_age_days = 0",
            "features.tool_output_spill.max_age_days must be at least 1",
        ),
    ] {
        let error = load_config_toml(
            &format!("[features.tool_output_spill]\nenabled = true\n{table}\n"),
            Vec::new(),
        )
        .await
        .expect_err(table);
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{table}");
        assert!(error.to_string().contains(message), "{error}");
    }
    Ok(())
}

const TOOL_OUTPUT_SPILL_TABLE: &str =
    "[features.tool_output_spill]\nenabled = false\nmax_file_bytes = 131072\nmax_age_days = 3\n";

/// Tool-output-spill R6.4: turning `tool_output_spill` on from the command line or with
/// `codex features enable/disable` (as `/experimental` does) changes only `enabled` and keeps
/// the limits of its table.
#[tokio::test]
async fn tool_output_spill_table_survives_toggles() -> anyhow::Result<()> {
    assert!(codex_config::is_structured_feature_path(&[
        "features",
        "tool_output_spill"
    ]));
    let config = load_config_toml(
        TOOL_OUTPUT_SPILL_TABLE,
        vec![(
            "features.tool_output_spill".to_string(),
            toml::Value::Boolean(true),
        )],
    )
    .await?;
    assert!(config.features.enabled(Feature::ToolOutputSpill));
    assert_eq!(config.tool_output_spill.max_file_bytes, 131_072);
    assert_eq!(config.tool_output_spill.max_age_days, 3);

    let home = tempfile::tempdir()?;
    let config_path = home.path().join("config.toml");
    std::fs::write(&config_path, TOOL_OUTPUT_SPILL_TABLE)?;
    for enabled in [true, false] {
        crate::config::edit::ConfigEditsBuilder::new(home.path())
            .set_feature_enabled("tool_output_spill", enabled)
            .apply_blocking()?;
        let written: toml::Value = toml::from_str(&std::fs::read_to_string(&config_path)?)?;
        let expected: toml::Value = toml::from_str(
            &TOOL_OUTPUT_SPILL_TABLE.replace("enabled = false", &format!("enabled = {enabled}")),
        )?;
        assert_eq!(written, expected);
    }
    Ok(())
}

/// Fork-features-default-on R2.4, R2.5: turning a default-on fork feature off persists an
/// explicit `false` (`enabled = false` inside an existing settings table, which keeps its other
/// settings) instead of clearing the key, so the next load does not fall back to the default;
/// turning it back on persists `true`.
#[tokio::test]
async fn disabling_a_default_on_fork_feature_writes_false() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let config_path = home.path().join("config.toml");
    std::fs::write(
        &config_path,
        "[features.exec_exit_notifications]\nexec_wait_timeout_ms = 1\n",
    )?;
    let features_at = |enabled: bool| -> anyhow::Result<toml::Value> {
        crate::config::edit::ConfigEditsBuilder::new(home.path())
            .set_feature_enabled("workflows", enabled)
            .set_feature_enabled("exec_exit_notifications", enabled)
            .set_feature_enabled("explorer_profile", enabled)
            .set_feature_enabled("agent_worktree_isolation", enabled)
            .apply_blocking()?;
        let written = std::fs::read_to_string(&config_path)?;
        Ok(toml::from_str::<toml::Value>(&written)?["features"].clone())
    };
    for enabled in [false, true] {
        let features = features_at(enabled)?;
        assert_eq!(features["workflows"], toml::Value::Boolean(enabled));
        assert_eq!(features["explorer_profile"], toml::Value::Boolean(enabled));
        assert_eq!(
            features["agent_worktree_isolation"],
            toml::Value::Boolean(enabled)
        );
        assert_eq!(
            features["exec_exit_notifications"],
            toml::Value::Table(toml::map::Map::from_iter([
                ("exec_wait_timeout_ms".to_string(), toml::Value::Integer(1)),
                ("enabled".to_string(), toml::Value::Boolean(enabled)),
            ]))
        );
        let config = load_config_toml(&std::fs::read_to_string(&config_path)?, Vec::new()).await?;
        for feature in [
            Feature::Workflows,
            Feature::ExecExitNotifications,
            Feature::ExplorerProfile,
            Feature::AgentWorktreeIsolation,
        ] {
            assert_eq!(config.features.enabled(feature), enabled, "{feature:?}");
        }
        assert_eq!(config.exec_exit_notifications.exec_wait_timeout_ms, 1);
    }
    Ok(())
}

/// Resolves the MultiAgentV2 namespace of `config_toml` from the production feature defaults,
/// without the unit-test hook of fork-features-default-on UC6.
fn resolve_namespace_with_production_defaults(
    config_toml: &str,
) -> std::io::Result<(ManagedFeatures, MultiAgentV2Config, Vec<String>)> {
    let cfg: ConfigToml = toml::from_str(config_toml)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    let configured = codex_features::Features::from_sources(
        codex_features::FeatureConfigSource {
            features: cfg.features.as_ref(),
            experimental_use_unified_exec_tool: None,
        },
        codex_features::FeatureConfigSource::default(),
        codex_features::FeatureOverrides::default(),
    );
    let mut warnings = Vec::new();
    let features = ManagedFeatures::from_configured_with_warnings(
        configured,
        /*feature_requirements*/ None,
        &mut warnings,
    )?;
    let multi_agent_v2 = crate::config::resolve_multi_agent_v2_config(&cfg);
    let (features, multi_agent_v2) = resolve_tool_namespace(
        cfg.features.as_ref(),
        features,
        multi_agent_v2,
        &mut warnings,
    )?;
    Ok((features, multi_agent_v2, warnings))
}

/// Fork-features-default-on R3.2: the reserved namespace set explicitly while isolation is on
/// only by default turns isolation off without a startup warning. Red while the warning did not
/// depend on whether a layer set the feature.
#[test]
fn default_on_isolation_with_reserved_namespace_is_off_without_a_warning() -> anyhow::Result<()> {
    let (features, multi_agent_v2, warnings) = resolve_namespace_with_production_defaults(
        "[features.multi_agent_v2]\nenabled = true\ntool_namespace = \"collaboration\"\n",
    )?;
    assert!(!features.enabled(Feature::AgentWorktreeIsolation));
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(
        multi_agent_v2.tool_namespace.as_deref(),
        Some(DEFAULT_MULTI_AGENT_V2_TOOL_NAMESPACE)
    );
    Ok(())
}

/// Fork-features-default-on R3.3: isolation that a config layer turns on (a boolean in
/// `[features]` or the `enabled` of its table) with the reserved namespace is still off with the
/// startup warning.
#[test]
fn explicit_isolation_with_reserved_namespace_still_warns() -> anyhow::Result<()> {
    for config_toml in [
        "[features]\nagent_worktree_isolation = true\n\n[features.multi_agent_v2]\nenabled = true\ntool_namespace = \"collaboration\"\n",
        "[features.multi_agent_v2]\nenabled = true\ntool_namespace = \"collaboration\"\n\n[features.agent_worktree_isolation]\nenabled = true\n",
    ] {
        let (features, multi_agent_v2, warnings) =
            resolve_namespace_with_production_defaults(config_toml)?;
        assert!(
            !features.enabled(Feature::AgentWorktreeIsolation),
            "{config_toml}"
        );
        assert_eq!(
            warnings,
            vec![AGENT_WORKTREE_ISOLATION_RESERVED_NAMESPACE_WARNING.to_string()],
            "{config_toml}"
        );
        assert_eq!(
            multi_agent_v2.tool_namespace.as_deref(),
            Some(DEFAULT_MULTI_AGENT_V2_TOOL_NAMESPACE),
            "{config_toml}"
        );
    }
    Ok(())
}

/// Fork-features-default-on R3.1, R3.4: with isolation on by default and no namespace set, the
/// MultiAgentV2 tools use `agents`; plaintext delivery loads with it and still fails with the
/// reserved namespace, with the same error as before.
#[test]
fn default_on_isolation_uses_agents() -> anyhow::Result<()> {
    let isolation_by_default = Feature::AgentWorktreeIsolation.default_enabled();
    let (features, multi_agent_v2, warnings) =
        resolve_namespace_with_production_defaults("[features.multi_agent_v2]\nenabled = true\n")?;
    assert_eq!(
        features.enabled(Feature::AgentWorktreeIsolation),
        isolation_by_default
    );
    assert_eq!(
        multi_agent_v2.tool_namespace.as_deref(),
        Some(if isolation_by_default {
            AGENT_WORKTREE_ISOLATION_TOOL_NAMESPACE
        } else {
            DEFAULT_MULTI_AGENT_V2_TOOL_NAMESPACE
        })
    );
    assert_eq!(warnings, Vec::<String>::new());

    let plaintext = resolve_namespace_with_production_defaults(
        "[features.multi_agent_v2]\nenabled = true\nmessage_delivery = \"plaintext\"\n",
    );
    if isolation_by_default {
        let (_, multi_agent_v2, _) = plaintext?;
        assert_eq!(
            multi_agent_v2.tool_namespace.as_deref(),
            Some(AGENT_WORKTREE_ISOLATION_TOOL_NAMESPACE)
        );
    } else {
        assert!(plaintext.is_err());
    }
    let reserved = resolve_namespace_with_production_defaults(
        "[features.multi_agent_v2]\nenabled = true\nmessage_delivery = \"plaintext\"\ntool_namespace = \"collaboration\"\n",
    )
    .expect_err("plaintext delivery with the reserved namespace should fail");
    assert_eq!(reserved.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(
        reserved.to_string(),
        "features.multi_agent_v2.message_delivery = \"plaintext\" requires features.multi_agent_v2.tool_namespace to be set to a non-reserved namespace"
    );
    Ok(())
}

/// Fork-features-default-on R6.1, R6.2: the unit-test configuration keeps every default-on fork
/// feature off and the namespace `collaboration`, unless the test sets the feature; a settings
/// table without `enabled` keeps the feature off, as it did while the feature was off by default.
#[tokio::test]
async fn upstream_unit_test_config_keeps_fork_features_off() -> anyhow::Result<()> {
    let config = crate::config::test_config().await;
    let defaults_on = codex_features::fork_default_on_features();
    assert!(!defaults_on.is_empty());
    for feature in &defaults_on {
        assert!(!config.features.enabled(*feature), "{feature:?}");
    }
    let config =
        load_config_toml("[features.multi_agent_v2]\nenabled = true\n", Vec::new()).await?;
    assert_eq!(
        config.multi_agent_v2.tool_namespace.as_deref(),
        Some(DEFAULT_MULTI_AGENT_V2_TOOL_NAMESPACE)
    );
    let config = load_config_toml(
        "[features]\nworkflows = true\n\n[features.exec_exit_notifications]\nexec_wait_timeout_ms = 1\n",
        vec![(
            "features.explorer_profile".to_string(),
            toml::Value::Boolean(true),
        )],
    )
    .await?;
    for feature in defaults_on {
        assert_eq!(
            config.features.enabled(feature),
            matches!(feature, Feature::Workflows | Feature::ExplorerProfile),
            "{feature:?}"
        );
    }
    assert_eq!(config.exec_exit_notifications.exec_wait_timeout_ms, 1);
    Ok(())
}

// The fork's tests below lived in `config_tests.rs` until upstream split it into focused modules
// (#65511, #65514).

/// Loads `config.toml` with `text` from a fresh home without managed configuration, the way the
/// former `config_tests.rs` built configs.
async fn load_without_managed_config(text: &str) -> std::io::Result<Config> {
    let codex_home = tempfile::TempDir::new()?;
    std::fs::write(codex_home.path().join(codex_config::CONFIG_TOML_FILE), text)?;
    crate::config::ConfigBuilder::without_managed_config_for_tests()
        .codex_home(codex_home.path().to_path_buf())
        .fallback_cwd(Some(codex_home.path().to_path_buf()))
        .build()
        .await
}

/// UC4, R4.2 of specs/fork-completion-2026-10-26.md: the cumulative spawn budget is gone, but a
/// config.toml that still sets `agents.max_spawned_threads_per_turn` loads. The key is ignored
/// with a startup warning, and the upstream agent limits still apply.
#[tokio::test]
async fn removed_max_spawned_threads_per_turn_loads_with_a_warning() -> std::io::Result<()> {
    let config = load_without_managed_config(
        r#"[agents]
max_spawned_threads_per_turn = 200
max_threads = 3
max_depth = 2

[agents.researcher]
description = "Research role."
"#,
    )
    .await?;

    assert_eq!(
        (config.agent_max_threads, config.agent_max_depth),
        (Some(3), 2)
    );
    assert_eq!(
        config
            .agent_roles
            .get("researcher")
            .and_then(|role| role.description.as_deref()),
        Some("Research role.")
    );
    assert_eq!(
        config
            .startup_warnings
            .iter()
            .filter(|warning| warning.contains("`agents.max_spawned_threads_per_turn`"))
            .collect::<Vec<_>>(),
        vec![
            "`agents.max_spawned_threads_per_turn` is deprecated and ignored. Codex no longer limits the total number of agents spawned for one input; remove this setting from config.toml or profile configuration files."
        ]
    );
    Ok(())
}

#[tokio::test]
async fn config_without_max_spawned_threads_per_turn_has_no_removal_warning() -> std::io::Result<()>
{
    let config = load_without_managed_config("[agents]\nmax_threads = 3\n").await?;

    assert!(
        !config
            .startup_warnings
            .iter()
            .any(|warning| warning.contains("max_spawned_threads_per_turn")),
        "{:?}",
        config.startup_warnings
    );
    Ok(())
}

#[tokio::test]
async fn multi_agent_v2_plaintext_message_delivery_requires_custom_namespace() -> std::io::Result<()>
{
    let err = load_without_managed_config(
        r#"[features.multi_agent_v2]
enabled = true
message_delivery = "plaintext"
"#,
    )
    .await
    .expect_err("plaintext delivery with the reserved default namespace should fail");

    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(
        err.to_string(),
        "features.multi_agent_v2.message_delivery = \"plaintext\" requires features.multi_agent_v2.tool_namespace to be set to a non-reserved namespace"
    );

    Ok(())
}

/// The backend rejects `spawn_agent` with an `isolation` parameter in the reserved default
/// namespace (R1.5). With worktree isolation enabled, an unset namespace becomes `agents` for
/// every MultiAgentV2 tool; an explicit reserved namespace turns isolation off for the session
/// with a startup warning instead of failing the load. Plaintext delivery keeps its own check on
/// the resulting namespace.
#[tokio::test]
async fn agent_worktree_isolation_uses_agents_unless_the_reserved_namespace_is_set()
-> std::io::Result<()> {
    let isolation_warnings = |config: &Config| {
        config
            .startup_warnings
            .iter()
            .filter(|warning| warning.contains("agent_worktree_isolation"))
            .cloned()
            .collect::<Vec<_>>()
    };

    // An unset namespace: the table form, the boolean form `/experimental` and
    // `codex features enable` write, and without `features.multi_agent_v2`, because the model
    // catalog selects MultiAgentV2 for most models without it.
    for unset in [
        "[features.multi_agent_v2]\nenabled = true\n\n[features.agent_worktree_isolation]\nenabled = true\nbase = \"head\"\n",
        "[features]\nmulti_agent_v2 = true\nagent_worktree_isolation = true\n",
        "[features.agent_worktree_isolation]\nenabled = true\n",
    ] {
        let config = load_without_managed_config(unset).await?;
        assert!(
            config.features.enabled(Feature::AgentWorktreeIsolation),
            "{unset}"
        );
        assert_eq!(
            config.multi_agent_v2.tool_namespace.as_deref(),
            Some("agents"),
            "{unset}"
        );
        assert_eq!(isolation_warnings(&config), Vec::<String>::new(), "{unset}");
    }
    let table = load_without_managed_config(
        "[features.multi_agent_v2]\nenabled = true\n\n[features.agent_worktree_isolation]\nenabled = true\nbase = \"head\"\n",
    )
    .await?;
    assert_eq!(table.agent_worktree_isolation.base, AgentWorktreeBase::Head);

    // The reserved namespace set explicitly: the session loads without isolation and warns.
    let reserved = load_without_managed_config(
        "[features.multi_agent_v2]\nenabled = true\ntool_namespace = \"collaboration\"\n\n[features.agent_worktree_isolation]\nenabled = true\n",
    )
    .await?;
    assert!(!reserved.features.enabled(Feature::AgentWorktreeIsolation));
    assert_eq!(
        reserved.multi_agent_v2.tool_namespace.as_deref(),
        Some("collaboration")
    );
    assert_eq!(
        isolation_warnings(&reserved),
        vec![AGENT_WORKTREE_ISOLATION_RESERVED_NAMESPACE_WARNING.to_string()]
    );

    // A custom namespace stays, and without isolation the default stays.
    let custom = load_without_managed_config(
        "[features.multi_agent_v2]\nenabled = true\ntool_namespace = \"delegation\"\n\n[features.agent_worktree_isolation]\nenabled = true\n",
    )
    .await?;
    assert!(custom.features.enabled(Feature::AgentWorktreeIsolation));
    assert_eq!(
        custom.multi_agent_v2.tool_namespace.as_deref(),
        Some("delegation")
    );
    let without_isolation =
        load_without_managed_config("[features.multi_agent_v2]\nenabled = true\n").await?;
    assert_eq!(
        without_isolation.multi_agent_v2.tool_namespace.as_deref(),
        Some("collaboration")
    );

    // Plaintext delivery passes with the namespace isolation chose and still fails with the
    // reserved one, isolation or not.
    let plaintext = load_without_managed_config(
        "[features.multi_agent_v2]\nenabled = true\nmessage_delivery = \"plaintext\"\n\n[features.agent_worktree_isolation]\nenabled = true\n",
    )
    .await?;
    assert_eq!(
        plaintext.multi_agent_v2.tool_namespace.as_deref(),
        Some("agents")
    );
    let err = load_without_managed_config(
        "[features.multi_agent_v2]\nenabled = true\nmessage_delivery = \"plaintext\"\ntool_namespace = \"collaboration\"\n\n[features.agent_worktree_isolation]\nenabled = true\n",
    )
    .await
    .expect_err("plaintext delivery with the reserved namespace should fail");
    assert_eq!(
        err.to_string(),
        "features.multi_agent_v2.message_delivery = \"plaintext\" requires features.multi_agent_v2.tool_namespace to be set to a non-reserved namespace"
    );
    Ok(())
}

/// `agents.enabled = false` wins over `features.multi_agent_v2`, also over the V3 selection
/// upstream honors on the V2 runtime (#64735); with agents enabled, the upstream selection holds
/// (docs/fork/01-multi-agent-runtime.md).
#[tokio::test]
async fn disabled_agents_win_over_multi_agent_v2_and_the_model_selection() -> std::io::Result<()> {
    use codex_protocol::protocol::MultiAgentVersion;

    let disabled = load_without_managed_config(
        "[agents]\nenabled = false\n\n[features.multi_agent_v2]\nenabled = true\n",
    )
    .await?;
    assert!(disabled.features.enabled(Feature::MultiAgentV2));
    assert_eq!(
        (
            disabled.multi_agent_version_override(Some(MultiAgentVersion::V3)),
            disabled.multi_agent_version_for_model(Some(MultiAgentVersion::V3)),
            disabled.multi_agent_version_from_features(),
        ),
        (
            Some(MultiAgentVersion::Disabled),
            MultiAgentVersion::Disabled,
            MultiAgentVersion::Disabled,
        )
    );

    let enabled =
        load_without_managed_config("[features.multi_agent_v2]\nenabled = true\n").await?;
    assert_eq!(
        (
            enabled.multi_agent_version_for_model(Some(MultiAgentVersion::V3)),
            enabled.multi_agent_version_for_model(Some(MultiAgentVersion::V1)),
        ),
        (MultiAgentVersion::V3, MultiAgentVersion::V2)
    );
    Ok(())
}
