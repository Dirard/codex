//! Fork: edits of a captured snapshot's ready environments. The lifecycle variants stay
//! private to `environment_selection::state`; the explorer profile and agent worktree
//! isolation change environments only through this helper.

use super::super::Lifecycle;
use super::TurnEnvironmentSnapshot;
use super::TurnEnvironmentState;
use crate::session::turn_context::TurnEnvironment;

impl TurnEnvironmentSnapshot {
    /// A copy whose ready environments went through `update`, in the captured order;
    /// starting and failed environments are kept as they are. The first error wins.
    pub(crate) fn fork_try_update_ready<E>(
        &self,
        mut update: impl FnMut(&mut TurnEnvironment) -> Result<(), E>,
    ) -> Result<Self, E> {
        let environments = self
            .environments
            .iter()
            .map(|state| match &state.lifecycle {
                Lifecycle::Ready(environment) => {
                    let mut environment = environment.clone();
                    update(&mut environment)?;
                    Ok(TurnEnvironmentState::ready(environment))
                }
                Lifecycle::Starting(_) | Lifecycle::Failed { .. } => Ok(state.clone()),
            })
            .collect::<Result<Vec<_>, E>>()?;
        Ok(Self {
            environments,
            status_mode: self.status_mode,
        })
    }

    /// A snapshot of ready environments, for tests outside `environment_selection`.
    #[cfg(test)]
    pub(crate) fn fork_ready_for_test(environments: Vec<TurnEnvironment>) -> Self {
        Self {
            environments: environments
                .into_iter()
                .map(TurnEnvironmentState::ready)
                .collect(),
            ..Self::default()
        }
    }
}
