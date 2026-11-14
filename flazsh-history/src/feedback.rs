//! Local count-only utility telemetry. No command strings, prefixes, keystroke
//! bytes or terminal output are needed to attribute accepted suggestions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Impression {
    pub episode_id: u64,
    pub candidate_id: i64,
    pub policy_version: u64,
    pub catalog_generation: u64,
    pub context_generation: u64,
    pub prefix_chars: u32,
    pub candidate_chars: u32,
    pub shown_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feedback {
    pub impression: Impression,
    pub accepted_chars: u32,
    pub retained_chars: u32,
    pub accept_actions: u32,
    pub correction_actions: u32,
    pub executed_begin_sequence: Option<u64>,
    /// Character-based estimate, not a measurement of physical keyboard presses.
    pub estimated_saved_keys: i64,
}

pub struct Episode {
    impression: Impression,
    accepted: u32,
    actions: u32,
    corrections: u32,
}
impl Episode {
    /// Call only after painting, never just because a request/reply was produced.
    /// Repaints of an unchanged candidate belong to the same episode.
    pub fn shown(impression: Impression) -> Option<Self> {
        if impression.prefix_chars >= impression.candidate_chars || impression.shown_at_ms < 0 {
            return None;
        }
        Some(Self {
            impression,
            accepted: 0,
            actions: 0,
            corrections: 0,
        })
    }
    pub fn accept(&mut self, inserted_chars: u32) {
        if inserted_chars == 0 {
            return;
        }
        self.accepted = self
            .accepted
            .saturating_add(inserted_chars)
            .min(self.impression.candidate_chars - self.impression.prefix_chars);
        self.actions = self.actions.saturating_add(1);
    }
    /// Count only editing actions attributable to correcting accepted text.
    pub fn correct(&mut self, actions: u32) {
        self.corrections = self.corrections.saturating_add(actions);
    }
    /// The client compares accepted spans with the command at preexec. A canceled
    /// editor has no execution linkage and gets no success credit or dislike label.
    pub fn finish(self, executed_begin_sequence: Option<u64>, retained_chars: u32) -> Feedback {
        let retained = if executed_begin_sequence.is_some() {
            retained_chars.min(self.accepted)
        } else {
            0
        };
        let saved = if executed_begin_sequence.is_some() {
            i64::from(retained) - i64::from(self.actions) - i64::from(self.corrections)
        } else {
            0
        };
        Feedback {
            impression: self.impression,
            accepted_chars: self.accepted,
            retained_chars: retained,
            accept_actions: self.actions,
            correction_actions: self.corrections,
            executed_begin_sequence,
            estimated_saved_keys: saved,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Metrics {
    pub eligible_commands: u64,
    pub shown_episodes: u64,
    pub useful_executed_accepts: u64,
    pub estimated_saved_keys: i64,
    pub correction_actions: u64,
    pub cancelled_episodes: u64,
}
impl Metrics {
    /// Separate from episode completion: commands without suggestions must remain
    /// in the denominator so excessive abstention cannot inflate the main metric.
    pub fn eligible_command(&mut self) {
        self.eligible_commands = self.eligible_commands.saturating_add(1);
    }
    pub fn observe(&mut self, feedback: &Feedback) {
        self.shown_episodes = self.shown_episodes.saturating_add(1);
        self.estimated_saved_keys = self
            .estimated_saved_keys
            .saturating_add(feedback.estimated_saved_keys);
        self.correction_actions = self
            .correction_actions
            .saturating_add(u64::from(feedback.correction_actions));
        if feedback.executed_begin_sequence.is_some() && feedback.retained_chars > 0 {
            self.useful_executed_accepts = self.useful_executed_accepts.saturating_add(1);
        } else if feedback.executed_begin_sequence.is_none() {
            self.cancelled_episodes = self.cancelled_episodes.saturating_add(1);
        }
    }
    pub fn saved_per_eligible_command(&self) -> Option<f64> {
        (self.eligible_commands > 0)
            .then(|| self.estimated_saved_keys as f64 / self.eligible_commands as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn impression() -> Impression {
        Impression {
            episode_id: 1,
            candidate_id: 1,
            policy_version: 1,
            catalog_generation: 1,
            context_generation: 1,
            prefix_chars: 2,
            candidate_chars: 10,
            shown_at_ms: 1,
        }
    }
    #[test]
    fn cancelled_accept_is_never_counted_as_success() {
        let mut episode = Episode::shown(impression()).unwrap();
        episode.accept(8);
        let feedback = episode.finish(None, 8);
        let mut metrics = Metrics::default();
        metrics.observe(&feedback);
        assert_eq!(metrics.useful_executed_accepts, 0);
        assert_eq!(metrics.estimated_saved_keys, 0);
    }
    #[test]
    fn partial_accept_credit_tracks_retained_text_and_corrections() {
        let mut episode = Episode::shown(impression()).unwrap();
        episode.accept(5);
        episode.accept(3);
        episode.correct(1);
        let feedback = episode.finish(Some(7), 6);
        assert_eq!(feedback.estimated_saved_keys, 3);
    }
    #[test]
    fn commands_without_suggestions_keep_the_utility_denominator_honest() {
        let mut metrics = Metrics::default();
        metrics.eligible_command();
        metrics.eligible_command();
        let mut episode = Episode::shown(impression()).unwrap();
        episode.accept(8);
        metrics.observe(&episode.finish(Some(1), 8));
        assert_eq!(metrics.saved_per_eligible_command(), Some(3.5));
    }
}
