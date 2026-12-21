//! Fork: the answer of a regular turn across the sampling passes of its task (P3-2).
//!
//! The worker samples again when input arrives before the turn closes (`worker.rs`). A pass
//! whose input the hooks block samples nothing, and upstream then completes the turn without
//! an answer. The turn keeps the answer of the pass before it instead.

use crate::session::turn_context::TurnContext;

/// The answer of the latest sampling pass, in the turn store.
struct PassAnswer(String);

/// The answer the next pass starts with.
pub(super) fn previous_answer(turn_context: &TurnContext) -> Option<String> {
    turn_context
        .extension_data
        .get::<PassAnswer>()
        .map(|answer| answer.0.clone())
}

/// Records the answer of a finished pass; `None` forgets the earlier one.
pub(super) fn keep_answer(turn_context: &TurnContext, answer: Option<&str>) {
    match answer {
        Some(answer) => {
            turn_context
                .extension_data
                .insert(PassAnswer(answer.to_owned()));
        }
        None => {
            turn_context.extension_data.remove::<PassAnswer>();
        }
    }
}
