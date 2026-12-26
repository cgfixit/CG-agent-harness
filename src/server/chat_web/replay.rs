//! When a web turn has stopped learning. A model can keep asking for pages it
//! already holds until `web.chat_tool_calls` is spent (#1427: 20 calls, the
//! last 17 adding nothing); each round costs a full prompt.

/// One call as asked, and whether its answer added evidence to the turn.
struct Asked {
    ask: String,
    added: bool,
}

/// The calls of one turn, in order. `round_start` splits the finished rounds
/// from the one running, so calls the model batched together never count
/// against each other.
#[derive(Default)]
pub(super) struct Replays {
    asked: Vec<Asked>,
    round_start: usize,
}

impl Replays {
    pub(super) fn begin_round(&mut self) {
        self.round_start = self.asked.len();
    }

    pub(super) fn record(&mut self, ask: String, added: bool) {
        self.asked.push(Asked { ask, added });
    }

    /// Whether the running round only repeated itself: nothing in it added
    /// evidence, and each call was already asked at least twice in finished
    /// rounds, at least once for nothing. So a new focus, a new page, a
    /// listing the same query advances and one complete verification pass all
    /// still run; the pass after that ends web use.
    pub(super) fn round_is_stale(&self) -> bool {
        let (finished, round) = self.asked.split_at(self.round_start);
        !round.is_empty()
            && round.iter().all(|call| {
                let mut passes = 0;
                let mut fruitless = false;
                for old in finished.iter().filter(|old| old.ask == call.ask) {
                    passes += 1;
                    fruitless |= !old.added;
                }
                !call.added && passes >= 2 && fruitless
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plays rounds of (ask, added) and returns the 1-based round that ends
    /// web use, or 0 when none does.
    fn stops_at(rounds: &[&[(&str, bool)]]) -> usize {
        let mut replays = Replays::default();
        for (index, round) in rounds.iter().enumerate() {
            replays.begin_round();
            for (ask, added) in *round {
                replays.record((*ask).into(), *added);
            }
            if replays.round_is_stale() {
                return index + 1;
            }
        }
        0
    }

    #[test]
    fn only_a_third_fruitless_pass_ends_web_use() {
        let (a, b, again_a, again_b) = (("a", true), ("b", true), ("a", false), ("b", false));
        // One verification pass over everything read, call by call or batched.
        assert_eq!(stops_at(&[&[a], &[b], &[again_a], &[again_b]]), 0);
        assert_eq!(stops_at(&[&[a, b], &[again_a, again_b]]), 0);
        // The pass after it.
        assert_eq!(stops_at(&[&[a], &[b], &[again_a], &[again_b], &[again_a]]), 5);
        assert_eq!(stops_at(&[&[a, b], &[again_a, again_b], &[again_b, again_a]]), 3);
        // The same query advancing a listing, then checked once.
        assert_eq!(stops_at(&[&[a], &[a], &[a], &[again_a]]), 0);
        assert_eq!(stops_at(&[&[a], &[a], &[a], &[again_a], &[again_a]]), 5);
        // Passages restored from an earlier turn: a full double pass still runs.
        assert_eq!(stops_at(&[&[again_a], &[again_b], &[again_a], &[again_b]]), 0);
        // Duplicates inside one batch are one round.
        assert_eq!(stops_at(&[&[a, again_a, again_a]]), 0);
        // One call that adds evidence, or a new ask, keeps the round alive.
        assert_eq!(stops_at(&[&[a], &[again_a], &[again_a, b]]), 0);
        assert_eq!(stops_at(&[&[a], &[again_a], &[again_a, ("new focus", false)]]), 0);
        assert_eq!(stops_at(&[&[]]), 0);
    }
}
