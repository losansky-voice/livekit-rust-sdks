// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Notices that the server does not answer an offer, although it is there.

use std::time::Duration;

use tokio::time::Instant;

/// A server that refuses an offer only logs it, so a missing answer is the only sign. Until one
/// comes no further offer can be made, and nothing new is sent or received.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// A pong may be so late before the line counts as silent.
const PONG_DELAY: Duration = Duration::from_secs(2);
/// One pause adds no more than this, so that it takes at least three messages without an answer. Fewer
/// could come from a line that stalls again and again.
const MOST_PER_PAUSE: Duration = Duration::from_secs(4);

/// Counts the time in which the server is heard while an offer is open. While nothing at all comes
/// from it, the connection stalls, and the answer may be on its way. The voice often goes on then, so
/// a silent line is left to the ping timeout.
#[derive(Debug)]
pub(super) struct AnswerWatch {
    /// Without a message for longer than this, the line was silent.
    longest_pause: Duration,
    open: Option<OpenOffer>,
}

#[derive(Debug)]
struct OpenOffer {
    last_heard: Instant,
    /// How long the server was heard since the offer.
    heard: Duration,
}

impl AnswerWatch {
    /// `ping_interval` is how often the server is asked for a pong.
    pub(super) fn new(ping_interval: Duration) -> Self {
        Self { longest_pause: ping_interval + PONG_DELAY, open: None }
    }

    /// An offer is about to be sent. It takes the place of the one before.
    pub(super) fn offer_sent(&mut self, now: Instant) {
        self.open = Some(OpenOffer { last_heard: now, heard: Duration::ZERO });
    }

    pub(super) fn answered(&mut self) {
        self.open = None;
    }

    /// Any message of the server has been handled. Returns `true`, once for each offer, if it has gone
    /// without an answer for too long.
    pub(super) fn server_heard(&mut self, now: Instant) -> bool {
        let Some(offer) = &mut self.open else { return false };
        let pause = now - offer.last_heard;
        offer.last_heard = now;
        if pause <= self.longest_pause {
            offer.heard += pause.min(MOST_PER_PAUSE);
        }
        let is_overdue = offer.heard >= ANSWER_TIMEOUT;
        if is_overdue {
            self.open = None;
        }
        is_overdue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// When the offer sent at second 0 is given up, if the server is heard at these seconds.
    fn given_up_at(heard: &[u64]) -> Option<u64> {
        let start = Instant::now();
        let mut watch = AnswerWatch::new(Duration::from_secs(5));
        watch.offer_sent(start);
        heard
            .iter()
            .copied()
            .find(|second| watch.server_heard(start + Duration::from_secs(*second)))
    }

    #[test]
    fn a_server_that_is_heard_but_does_not_answer_is_noticed() {
        assert_eq!(given_up_at(&[3, 8, 13, 18]), Some(13));
        assert_eq!(given_up_at(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]), Some(10));
    }

    #[test]
    fn silence_does_not_count() {
        assert_eq!(given_up_at(&[1, 13, 14]), None);
        // What was heard before and after it does.
        assert_eq!(given_up_at(&[4, 16, 19, 22]), Some(22));
    }

    /// The answer may be right behind the message that ends the second one.
    #[test]
    fn two_stalls_in_a_row_are_not_enough() {
        assert_eq!(given_up_at(&[6, 12]), None);
        assert_eq!(given_up_at(&[6, 12, 18]), Some(18));
    }

    #[test]
    fn an_answer_or_a_later_offer_ends_the_watch() {
        let start = Instant::now();
        let at = |second| start + Duration::from_secs(second);
        let mut watch = AnswerWatch::new(Duration::from_secs(5));
        watch.offer_sent(start);
        watch.answered();
        assert!(!watch.server_heard(at(6)) && !watch.server_heard(at(12)));
        watch.offer_sent(at(12));
        assert!(!watch.server_heard(at(18)));
        watch.offer_sent(at(18));
        assert!(!watch.server_heard(at(24)));
        assert!(!watch.server_heard(at(30)));
        assert!(watch.server_heard(at(36)));
        assert!(!watch.server_heard(at(42)), "reported twice");
    }
}
