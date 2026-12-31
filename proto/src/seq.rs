//! Sequence tracking per §4.2: duplicate detection, gap reporting and re-arming for
//! resume after device reset.
//!
//! Senders stamp each frame of an ordered flow with a `u32` sequence number that
//! increments by one and wraps modulo 2^32. Receivers run one [`SeqTracker`] per flow.
//! USB bulk endpoints already guarantee ordered, CRC-protected delivery, so gaps and
//! duplicates only appear after peer resets or host-side retransmission logic — the
//! tracker's job is to make those visible instead of silently corrupting stream state.

/// Sequences up to this far *behind* the expected one are treated as duplicates
/// (re-delivery of recently consumed frames). Older ones are stale replays.
const DUP_WINDOW: i64 = 1 << 16;

/// What the receiver should make of an observed sequence number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeqOutcome {
    /// First sighting of this sequence; the tracker advanced. Accept the payload.
    InOrder,
    /// A sequence already consumed within the duplicate window. Drop the payload.
    Duplicate,
    /// Far older than the duplicate window: a replay from a peer that restarted its
    /// counter without telling us. Drop the payload; consider resetting the session.
    Stale,
    /// Accepted, but `missed` sequences were never seen (transport loss or peer reset).
    /// The tracker advanced past the gap.
    Gap { missed: u32 },
}

/// Wrap-safe sequence observer for one flow direction.
#[derive(Debug, Clone)]
pub struct SeqTracker {
    /// Next sequence expected to arrive InOrder.
    next: u32,
    in_order: u64,
    duplicates: u64,
    stale: u64,
    gaps: u64,
}

impl SeqTracker {
    /// Tracker for a flow whose next expected sequence is `start` (typically 0, or the
    /// value the peer resumed at after a reset).
    pub fn new(start: u32) -> SeqTracker {
        SeqTracker {
            next: start,
            in_order: 0,
            duplicates: 0,
            stale: 0,
            gaps: 0,
        }
    }

    /// The sequence the next in-order frame should carry.
    pub fn expect(&self) -> u32 {
        self.next
    }

    /// Classify an observed sequence and update internal state accordingly.
    ///
    /// Distances are computed with wrapping arithmetic, so behaviour is identical
    /// across the `u32::MAX → 0` boundary. Distances beyond ±2^31 are inherently
    /// ambiguous and classified by their wrapped sign.
    pub fn observe(&mut self, seq: u32) -> SeqOutcome {
        // Signed distance from expected, valid across wrap-around.
        let dist = seq.wrapping_sub(self.next) as i32 as i64;
        if dist == 0 {
            self.next = self.next.wrapping_add(1);
            self.in_order += 1;
            SeqOutcome::InOrder
        } else if dist > 0 {
            // Frame arrived ahead of expectation: accept it, report what we missed.
            let missed = dist as u32;
            self.next = seq.wrapping_add(1);
            self.gaps += 1;
            SeqOutcome::Gap { missed }
        } else if dist >= -DUP_WINDOW {
            self.duplicates += 1;
            SeqOutcome::Duplicate
        } else {
            self.stale += 1;
            SeqOutcome::Stale
        }
    }

    /// Re-arm after a device reset / session restart: from now on, `seq` and anything
    /// after it counts as fresh. Counters are preserved.
    pub fn reset_to(&mut self, seq: u32) {
        self.next = seq;
    }

    /// Observations so far: (in-order, duplicates, stale, gaps).
    pub fn counts(&self) -> (u64, u64, u64, u64) {
        (self.in_order, self.duplicates, self.stale, self.gaps)
    }
}

impl Default for SeqTracker {
    fn default() -> Self {
        SeqTracker::new(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_order_advances() {
        let mut t = SeqTracker::new(0);
        assert_eq!(t.observe(0), SeqOutcome::InOrder);
        assert_eq!(t.observe(1), SeqOutcome::InOrder);
        assert_eq!(t.observe(2), SeqOutcome::InOrder);
        assert_eq!(t.expect(), 3);
        assert_eq!(t.counts(), (3, 0, 0, 0));
    }

    #[test]
    fn duplicates_within_window_are_flagged_and_dropped() {
        let mut t = SeqTracker::new(0);
        for s in 0..5 {
            assert_eq!(t.observe(s), SeqOutcome::InOrder);
        }
        // re-delivery of recent frames
        assert_eq!(t.observe(4), SeqOutcome::Duplicate);
        assert_eq!(t.observe(3), SeqOutcome::Duplicate);
        assert_eq!(t.observe(0), SeqOutcome::Duplicate);
        // ...but far-behind replays are stale, not duplicates
        assert_eq!(
            t.observe(0u32.wrapping_sub(DUP_WINDOW as u32 + 1)),
            SeqOutcome::Stale
        );
        assert_eq!(t.expect(), 5); // state unchanged by drops
        assert_eq!(t.counts(), (5, 3, 1, 0));
    }

    #[test]
    fn gaps_are_reported_with_missed_count() {
        let mut t = SeqTracker::new(0);
        assert_eq!(t.observe(0), SeqOutcome::InOrder);
        assert_eq!(t.observe(3), SeqOutcome::Gap { missed: 2 }); // seqs 1,2 lost
        assert_eq!(t.observe(4), SeqOutcome::InOrder);
        assert_eq!(t.expect(), 5);
        assert_eq!(t.counts(), (2, 0, 0, 1));
    }

    #[test]
    fn wrap_around_is_seamless() {
        let mut t = SeqTracker::new(u32::MAX - 1);
        assert_eq!(t.observe(u32::MAX - 1), SeqOutcome::InOrder);
        assert_eq!(t.observe(u32::MAX), SeqOutcome::InOrder);
        assert_eq!(t.observe(0), SeqOutcome::InOrder); // wrapped
        assert_eq!(t.observe(1), SeqOutcome::InOrder);
        assert_eq!(t.observe(0), SeqOutcome::Duplicate); // re-delivered just over the wrap
        assert_eq!(t.observe(u32::MAX), SeqOutcome::Duplicate);
        assert_eq!(t.expect(), 2);
    }

    #[test]
    fn huge_forward_jump_is_a_gap_not_a_wrap_confusion() {
        let mut t = SeqTracker::new(0);
        // 1000 ahead: accepted with a gap report
        assert_eq!(t.observe(1000), SeqOutcome::Gap { missed: 1000 });
        assert_eq!(t.expect(), 1001);
    }

    #[test]
    fn reset_to_rearms_for_resume_after_device_reset() {
        let mut t = SeqTracker::new(0);
        t.observe(0);
        t.observe(1);
        // device restarted its counter; host re-arms at an arbitrary resume point
        t.reset_to(0x9000_0000);
        assert_eq!(t.observe(0x9000_0000), SeqOutcome::InOrder);
        assert_eq!(t.observe(0x8000_0000), SeqOutcome::Stale); // old counter value: rejected
        assert_eq!(t.counts().0, 3);
    }

    #[test]
    fn default_starts_at_zero() {
        let t = SeqTracker::default();
        assert_eq!(t.expect(), 0);
    }
}
