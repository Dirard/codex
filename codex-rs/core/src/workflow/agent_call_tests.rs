use super::*;
use pretty_assertions::assert_eq;

/// Dialects R2.4: the nearest supported effort below the requested one, or the lowest.
#[test]
fn unsupported_efforts_fall_to_the_nearest_lower_one() {
    let presets = |efforts: &[ReasoningEffort]| -> Vec<ReasoningEffortPreset> {
        efforts
            .iter()
            .map(|effort| ReasoningEffortPreset {
                effort: effort.clone(),
                description: String::new(),
            })
            .collect()
    };
    let custom = ReasoningEffort::Custom("turbo".to_string());
    for (requested, supported, expected) in [
        (
            ReasoningEffort::Max,
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::XHigh,
                ReasoningEffort::High,
            ],
            Some(ReasoningEffort::XHigh),
        ),
        (
            ReasoningEffort::Medium,
            vec![ReasoningEffort::High, ReasoningEffort::Low],
            Some(ReasoningEffort::Low),
        ),
        (
            ReasoningEffort::Low,
            vec![ReasoningEffort::High, ReasoningEffort::Medium],
            Some(ReasoningEffort::Medium),
        ),
        (ReasoningEffort::Max, vec![custom], None),
        (ReasoningEffort::Max, vec![], None),
    ] {
        let rank = explorer_profile::effort_rank(&requested).expect("a known effort");
        assert_eq!(
            nearest_effort(rank, &presets(&supported)),
            expected,
            "{requested} of {supported:?}"
        );
    }
}
