//! Clipboard synchronisation policy, kept free of I/O so it can be tested directly.
//!
//! Three hazards drive this design:
//!
//! * **Echo.** Writing a received clipboard onto the local machine bumps the local
//!   change counter, which looks exactly like the user copying something. Left alone,
//!   two machines bounce the same content back and forth forever.
//! * **Races.** If both machines copy at nearly the same moment, the announcements can
//!   arrive out of order. A generation counter decides the winner, so both ends converge
//!   on the same content instead of flapping.
//! * **Bursts.** One user-visible copy is rarely one clipboard write. Browsers, Office
//!   and editors publish plain text, then HTML, then further formats, and Windows
//!   advances its clipboard sequence number on *every* one of those calls. Announcing
//!   each tick would transmit the same selection several times over - trivial for text,
//!   but the same image or file set sent three times on a burst. So a change must hold
//!   still for one full poll before it is announced.

use skm_core::clipboard::ClipboardOffer;

#[derive(Debug)]
pub struct ClipboardSync {
    /// Generation counter for clipboards originating on this machine.
    local_seq: u64,
    /// Change counter value at the last poll, used to detect a real change.
    last_seen_change: u64,
    /// Change counter value produced by our own write, which must not be re-broadcast.
    self_written: Option<u64>,
    /// Highest generation accepted from a peer.
    accepted_remote_seq: u64,
    /// A change seen but not yet announced, held back until it stops moving.
    pending: Option<u64>,
}

/// What a poll of the local clipboard concluded.
#[derive(Debug, PartialEq, Eq)]
pub enum PollOutcome {
    /// Nothing changed.
    Unchanged,
    /// The change was our own write being echoed back; ignore it.
    OwnWrite,
    /// A change is in progress. The application is still writing formats, so wait for it
    /// to settle rather than announcing a half-published clipboard.
    Settling,
    /// The user copied something and it has stopped changing. Announce it.
    Changed { seq: u64 },
}

impl ClipboardSync {
    pub fn new(initial_change: u64) -> Self {
        Self {
            local_seq: 0,
            last_seen_change: initial_change,
            self_written: None,
            accepted_remote_seq: 0,
            pending: None,
        }
    }

    /// Feeds the current platform change counter and decides what to do.
    ///
    /// Announcing is deferred by one poll: a change is only reported once the counter
    /// has held the same value across two consecutive calls. A burst of writes from one
    /// copy therefore collapses into a single announcement of the final content.
    pub fn poll(&mut self, change_count: u64) -> PollOutcome {
        if change_count != self.last_seen_change {
            self.last_seen_change = change_count;

            if self.self_written == Some(change_count) {
                // Our own write completing. Any announcement queued by the earlier
                // writes of this same operation must be cancelled with it, otherwise the
                // clipboard we just received would be echoed straight back.
                self.self_written = None;
                self.pending = None;
                return PollOutcome::OwnWrite;
            }

            // Something changed; hold it until the next poll confirms it has settled.
            self.pending = Some(change_count);
            return PollOutcome::Settling;
        }

        // Counter is steady. Announce a pending change now that it has stopped moving.
        match self.pending.take() {
            Some(_) => {
                self.local_seq += 1;
                PollOutcome::Changed {
                    seq: self.local_seq,
                }
            }
            None => PollOutcome::Unchanged,
        }
    }

    /// Records the change counter produced by writing a received clipboard locally.
    ///
    /// Deliberately leaves `last_seen_change` alone. Advancing it here would make the
    /// next poll return `Unchanged` and the echo check below would never run - which
    /// matters because the counter read back after a write is not always the one the
    /// next poll observes. Windows bumps it once per `SetClipboardData` call, and macOS
    /// updates `changeCount` asynchronously.
    pub fn note_local_write(&mut self, change_count: u64) {
        self.self_written = Some(change_count);
    }

    /// Whether an incoming offer is newer than what has already been applied.
    ///
    /// Equal generations are rejected so a retransmitted announcement does not cause the
    /// clipboard to be fetched and rewritten a second time.
    pub fn should_accept(&self, offer: &ClipboardOffer) -> bool {
        offer.seq > self.accepted_remote_seq
    }

    pub fn mark_accepted(&mut self, seq: u64) {
        self.accepted_remote_seq = self.accepted_remote_seq.max(seq);
    }

    pub fn local_seq(&self) -> u64 {
        self.local_seq
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skm_core::screen::ScreenId;

    fn offer(seq: u64) -> ClipboardOffer {
        ClipboardOffer::new(seq, ScreenId::new("peer"))
    }

    #[test]
    fn a_steady_clipboard_reports_nothing() {
        let mut s = ClipboardSync::new(10);
        assert_eq!(s.poll(10), PollOutcome::Unchanged);
        assert_eq!(s.poll(10), PollOutcome::Unchanged);
    }

    #[test]
    fn a_user_copy_is_announced_once_it_settles() {
        let mut s = ClipboardSync::new(10);
        // First sighting is held back - the application may still be writing formats.
        assert_eq!(s.poll(11), PollOutcome::Settling);
        // Steady on the next poll, so it is announced.
        assert_eq!(s.poll(11), PollOutcome::Changed { seq: 1 });
        // And not announced twice.
        assert_eq!(s.poll(11), PollOutcome::Unchanged);
    }

    #[test]
    fn a_burst_of_writes_produces_a_single_announcement() {
        let mut s = ClipboardSync::new(10);

        // One user-visible copy that publishes text, then HTML, then one more format.
        // Windows advances the sequence number on each, as observed in practice.
        assert_eq!(s.poll(11), PollOutcome::Settling);
        assert_eq!(s.poll(12), PollOutcome::Settling);
        assert_eq!(s.poll(13), PollOutcome::Settling);

        // Only when it stops moving is one announcement emitted, carrying the final
        // state rather than three copies of the same selection.
        assert_eq!(s.poll(13), PollOutcome::Changed { seq: 1 });
        assert_eq!(s.local_seq(), 1, "a burst must consume exactly one generation");
    }

    #[test]
    fn separate_copies_still_get_separate_generations() {
        let mut s = ClipboardSync::new(10);
        s.poll(11);
        assert_eq!(s.poll(11), PollOutcome::Changed { seq: 1 });

        s.poll(20);
        assert_eq!(s.poll(20), PollOutcome::Changed { seq: 2 });
    }

    #[test]
    fn our_own_write_is_not_rebroadcast() {
        let mut s = ClipboardSync::new(10);

        // Applying a received clipboard bumps the platform counter to 11.
        s.note_local_write(11);

        // The poll that observes it must not announce anything.
        assert_eq!(s.poll(11), PollOutcome::OwnWrite);
        // Nor on any later poll.
        assert_eq!(s.poll(11), PollOutcome::Unchanged);
        // And it must not have consumed a generation number.
        assert_eq!(s.local_seq(), 0);
    }

    #[test]
    fn a_multi_write_echo_is_cancelled_rather_than_announced() {
        let mut s = ClipboardSync::new(10);

        // Writing a received clipboard locally also takes several calls: publishing HTML
        // writes the markup and then the plain-text fallback. The intermediate ticks
        // look like a fresh copy until the final one is recognised as our own.
        s.note_local_write(12);
        assert_eq!(s.poll(11), PollOutcome::Settling);
        assert_eq!(s.poll(12), PollOutcome::OwnWrite);

        // The queued announcement must have been cancelled, or the clipboard we just
        // received would be echoed straight back to the peer.
        assert_eq!(s.poll(12), PollOutcome::Unchanged);
        assert_eq!(s.local_seq(), 0);
    }

    #[test]
    fn a_real_copy_after_our_write_still_propagates() {
        let mut s = ClipboardSync::new(10);
        s.note_local_write(11);
        assert_eq!(s.poll(11), PollOutcome::OwnWrite);

        // The user now copies something themselves.
        assert_eq!(s.poll(12), PollOutcome::Settling);
        assert_eq!(s.poll(12), PollOutcome::Changed { seq: 1 });
    }

    #[test]
    fn out_of_order_offers_do_not_overwrite_newer_content() {
        let mut s = ClipboardSync::new(0);
        assert!(s.should_accept(&offer(5)));
        s.mark_accepted(5);

        // A delayed older announcement must lose.
        assert!(!s.should_accept(&offer(3)));
        // A duplicate must not be applied twice.
        assert!(!s.should_accept(&offer(5)));
        // Genuinely newer content wins.
        assert!(s.should_accept(&offer(6)));
    }

    #[test]
    fn two_machines_copying_in_turn_converge() {
        // Machine A copies, B applies it, then B copies and A applies that.
        let mut a = ClipboardSync::new(100);
        let mut b = ClipboardSync::new(200);

        a.poll(101);
        let PollOutcome::Changed { seq: a_seq } = a.poll(101) else {
            panic!("A should have announced a copy");
        };
        assert!(b.should_accept(&offer(a_seq)));
        b.mark_accepted(a_seq);
        b.note_local_write(201);
        assert_eq!(b.poll(201), PollOutcome::OwnWrite);

        // Now the user copies on B.
        b.poll(202);
        let PollOutcome::Changed { seq: b_seq } = b.poll(202) else {
            panic!("B should have announced its own copy");
        };
        assert!(a.should_accept(&offer(b_seq)));
        a.mark_accepted(b_seq);
        a.note_local_write(102);
        assert_eq!(a.poll(102), PollOutcome::OwnWrite);

        // Neither side is left with a pending announcement, so the loop terminates.
        assert_eq!(a.poll(102), PollOutcome::Unchanged);
        assert_eq!(b.poll(202), PollOutcome::Unchanged);
    }
}
