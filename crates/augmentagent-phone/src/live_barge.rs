//! When caller speech means "stop talking" on the GPT-Live path (#2678).
//!
//! The provider stops generating by itself when the caller interrupts, but
//! Twilio goes on playing what it already holds. This decides when that queue
//! is stale. It sees transcript text and keeps it only for the utterance being
//! spoken; nothing here logs or stores it.
use crate::{live_session::LiveInput, relay::BargeIn};

/// Quiet that separates two utterances, as in [`crate::live_goodbye`].
const UTTERANCE_GAP_MS: f64 = 800.;
const MAX_TEXT: usize = 512;

#[derive(Default)]
pub struct LiveBargeIn {
    text: String,
    last_end: Option<f64>,
    /// This utterance began before the audio now queued (it is what Jarvis is
    /// answering), or it has already cleared the queue once.
    spent: bool,
}

impl LiveBargeIn {
    /// Answer audio arrived while nothing was queued: whatever the caller was
    /// saying until now is the question, not an interruption. Late words of it
    /// may still come in.
    pub fn output_started(&mut self) {
        self.spent = true;
    }

    /// `true` when this transcript completes a real interruption of `queued`
    /// output. At most once per utterance.
    pub fn interrupts(&mut self, input: &LiveInput, rules: &BargeIn, queued: bool) -> bool {
        let LiveInput::Transcript {
            user: true,
            text,
            start_ms,
            end_ms,
            ..
        } = input
        else {
            return false;
        };
        if self
            .last_end
            .is_none_or(|end| *start_ms - end >= UTTERANCE_GAP_MS)
        {
            self.text.clear();
            self.spent = false;
        }
        self.last_end = Some(self.last_end.map_or(*end_ms, |end| end.max(*end_ms)));
        if self.text.len() + text.len() <= MAX_TEXT {
            self.text.push_str(text);
        }
        let stops = queued
            && !self.spent
            && self.text.split_whitespace().count() >= rules.min_words()
            && !rules.is_backchannel(&self.text);
        self.spent |= stops;
        stops
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heard(text: &str, start_ms: f64, end_ms: f64) -> LiveInput {
        LiveInput::Transcript {
            event_id: "e".into(),
            user: true,
            text: text.into(),
            start_ms,
            end_ms,
        }
    }

    #[test]
    fn words_add_up_across_deltas_and_stop_the_queue_once() {
        let (mut barge, rules) = (LiveBargeIn::default(), BargeIn::default());
        barge.output_started();
        assert!(!barge.interrupts(&heard("no", 1_000., 1_100.), &rules, true));
        assert!(!barge.interrupts(&heard(" wait", 1_100., 1_200.), &rules, true));
        assert!(barge.interrupts(&heard(" stop", 1_200., 1_300.), &rules, true));
        assert!(
            !barge.interrupts(&heard(" please", 1_300., 1_400.), &rules, true),
            "once per utterance"
        );
        assert!(barge.interrupts(&heard("use tomorrow instead", 3_000., 3_400.), &rules, true));
    }

    #[test]
    fn listening_sounds_and_speech_over_silence_stop_nothing() {
        let (mut barge, rules) = (LiveBargeIn::default(), BargeIn::default());
        for (i, text) in ["mm hmm", "yeah", "got it"].into_iter().enumerate() {
            let at = i as f64 * 1_000.;
            assert!(
                !barge.interrupts(&heard(text, at, at + 100.), &rules, true),
                "{text}"
            );
        }
        assert!(!barge.interrupts(
            &heard("what is on my calendar", 9_000., 9_900.),
            &rules,
            false
        ));
    }

    #[test]
    fn late_words_of_the_question_do_not_stop_its_answer() {
        let (mut barge, rules) = (LiveBargeIn::default(), BargeIn::default());
        assert!(!barge.interrupts(&heard("what is on", 0., 500.), &rules, false));
        barge.output_started();
        assert!(!barge.interrupts(&heard(" my calendar today", 500., 900.), &rules, true));
        assert!(barge.interrupts(
            &heard("actually never mind that", 2_000., 2_500.),
            &rules,
            true
        ));
    }

    #[test]
    fn jarviss_own_words_are_not_the_callers() {
        let own = LiveInput::Transcript {
            event_id: "e".into(),
            user: false,
            text: "here is your calendar".into(),
            start_ms: 0.,
            end_ms: 900.,
        };
        assert!(!LiveBargeIn::default().interrupts(&own, &BargeIn::default(), true));
    }
}
