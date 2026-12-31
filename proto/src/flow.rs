//! Credit-based flow control (§4.2): "device advertises free ring-buffer credit in
//! STAT; host never overruns the encoder input queue."
//!
//! The device sends [`StatPayload`] frames reporting how many bytes of its input ring
//! buffer are currently free. The host side runs a [`CreditLedger`]: it may only queue
//! `DATA_IN` bytes that the ledger has covered with credit, so even if STAT updates
//! lag, the host's view can never promise more than the device ever advertised.

/// Exact payload length of a STAT frame.
pub const STAT_PAYLOAD_LEN: usize = 4;

/// Credit assumed before the first STAT arrives. Zero is the safe default (§4.2: the
/// host must not overrun); callers that know the device's ring size from a capability
/// report may seed a larger value with [`CreditLedger::with_initial`].
pub const INITIAL_CREDIT_BYTES: u64 = 0;

/// STAT frame payload: free space in the device input ring buffer, in bytes,
/// big-endian `u32`. Fixed 4 bytes — any other length is rejected by [`StatPayload::decode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatPayload {
    pub free_input_bytes: u32,
}

impl StatPayload {
    /// Serialise for a STAT frame.
    pub fn encode(&self) -> Vec<u8> {
        self.free_input_bytes.to_be_bytes().to_vec()
    }

    /// Parse a STAT payload; wrong lengths are an error, never a panic (§9).
    pub fn decode(bytes: &[u8]) -> Result<StatPayload, StatError> {
        if bytes.len() != STAT_PAYLOAD_LEN {
            return Err(StatError::BadLength(bytes.len()));
        }
        Ok(StatPayload {
            free_input_bytes: u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatError {
    BadLength(usize),
}

impl std::fmt::Display for StatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StatError::BadLength(n) => {
                write!(f, "STAT payload must be {STAT_PAYLOAD_LEN} bytes, got {n}")
            }
        }
    }
}

impl std::error::Error for StatError {}

/// Host-side credit state machine.
///
/// Invariants (enforced, exhaustively tested):
/// - `available()` never underflows below zero and never exceeds what the device has
///   advertised minus local reservations.
/// - [`CreditLedger::reserve`] is all-or-nothing: a failed reservation changes nothing.
/// - STAT values replace the authoritative device view; they are never accumulated, so
///   a lost or late STAT cannot inflate credit.
#[derive(Debug, Clone)]
pub struct CreditLedger {
    available: u64,
    stat_seen: bool,
    stats_applied: u64,
    reserve_attempts: u64,
    reserve_denied: u64,
}

impl CreditLedger {
    /// Ledger starting with [`INITIAL_CREDIT_BYTES`] credit (zero until the first STAT).
    pub fn new() -> CreditLedger {
        CreditLedger::with_initial(INITIAL_CREDIT_BYTES)
    }

    /// Ledger seeded with an initial credit (e.g. from a capability report).
    pub fn with_initial(initial: u64) -> CreditLedger {
        CreditLedger {
            available: initial,
            stat_seen: initial > 0,
            stats_applied: 0,
            reserve_attempts: 0,
            reserve_denied: 0,
        }
    }

    /// Apply a STAT frame's report. The device's number is authoritative: it replaces
    /// the available credit (minus nothing — the device knows what it has consumed).
    pub fn apply_stat(&mut self, stat: &StatPayload) {
        self.available = u64::from(stat.free_input_bytes);
        self.stat_seen = true;
        self.stats_applied += 1;
    }

    /// Bytes the host may currently queue for `DATA_IN`.
    pub fn available(&self) -> u64 {
        self.available
    }

    /// True once at least one STAT has been applied (before that, credit is whatever
    /// the ledger was seeded with — zero by default, i.e. nothing may be sent).
    pub fn stat_seen(&self) -> bool {
        self.stat_seen
    }

    /// Reserve `n` bytes for sending, atomically. Returns false (state unchanged) if
    /// credit is insufficient — the caller must wait for the next STAT rather than
    /// push data (§4.2: host never overruns the input queue).
    pub fn reserve(&mut self, n: u64) -> bool {
        self.reserve_attempts += 1;
        if n <= self.available {
            self.available -= n;
            true
        } else {
            self.reserve_denied += 1;
            false
        }
    }

    /// How many more bytes of credit are needed before `reserve(n)` would succeed.
    pub fn shortfall(&self, n: u64) -> u64 {
        n.saturating_sub(self.available)
    }

    /// Counters for logging/tests: (stats applied, reserve attempts, reserves denied).
    pub fn counters(&self) -> (u64, u64, u64) {
        (
            self.stats_applied,
            self.reserve_attempts,
            self.reserve_denied,
        )
    }
}

impl Default for CreditLedger {
    fn default() -> Self {
        CreditLedger::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_payload_roundtrips_and_validates_length() {
        let s = StatPayload {
            free_input_bytes: 0xDEAD_BEEF,
        };
        let enc = s.encode();
        assert_eq!(enc.len(), STAT_PAYLOAD_LEN);
        assert_eq!(enc, vec![0xDE, 0xAD, 0xBE, 0xEF]); // big-endian per §4.2 convention
        assert_eq!(StatPayload::decode(&enc).unwrap(), s);
        assert_eq!(StatPayload::decode(&[]), Err(StatError::BadLength(0)));
        assert_eq!(StatPayload::decode(&[0; 3]), Err(StatError::BadLength(3)));
        assert_eq!(StatPayload::decode(&[0; 5]), Err(StatError::BadLength(5)));
        // extremes survive the round trip
        let max = StatPayload {
            free_input_bytes: u32::MAX,
        };
        assert_eq!(StatPayload::decode(&max.encode()).unwrap(), max);
    }

    #[test]
    fn no_credit_before_first_stat() {
        let mut l = CreditLedger::new();
        assert!(!l.stat_seen());
        assert_eq!(l.available(), 0);
        assert!(!l.reserve(1)); // nothing may be sent yet
        assert_eq!(l.shortfall(100), 100);
        assert_eq!(l.counters(), (0, 1, 1));
    }

    #[test]
    fn reserve_is_atomic_and_exact_fit_works() {
        let mut l = CreditLedger::new();
        l.apply_stat(&StatPayload {
            free_input_bytes: 1000,
        });
        assert!(l.stat_seen());
        assert_eq!(l.available(), 1000);
        assert!(l.reserve(1000)); // exact fit
        assert_eq!(l.available(), 0);
        assert!(!l.reserve(1)); // now empty
        assert_eq!(l.available(), 0); // unchanged by the failure
        assert_eq!(l.counters(), (1, 2, 1));
    }

    #[test]
    fn stat_replaces_never_accumulates() {
        let mut l = CreditLedger::new();
        l.apply_stat(&StatPayload {
            free_input_bytes: 500,
        });
        l.reserve(400);
        assert_eq!(l.available(), 100);
        // device reports 200 free *now*: authoritative replacement, not 100+200
        l.apply_stat(&StatPayload {
            free_input_bytes: 200,
        });
        assert_eq!(l.available(), 200);
        // a later STAT reflecting consumption shrinks credit again
        l.apply_stat(&StatPayload {
            free_input_bytes: 50,
        });
        assert_eq!(l.available(), 50);
        assert!(!l.reserve(51));
        assert!(l.reserve(50));
    }

    #[test]
    fn seeded_initial_credit_behaves() {
        let mut l = CreditLedger::with_initial(4096);
        assert!(l.stat_seen()); // seeded credit counts as known state
        assert!(l.reserve(4096));
        assert!(!l.reserve(1));
        l.apply_stat(&StatPayload {
            free_input_bytes: 10,
        });
        assert!(l.reserve(10));
    }

    #[test]
    fn adversarial_sequences_never_underflow_or_overflow() {
        let mut l = CreditLedger::new();
        let mut highest_seen = 0u64;
        for i in 0..1000u32 {
            if i % 3 == 0 {
                let v = (i as u64 * 7919) % 65_536;
                l.apply_stat(&StatPayload {
                    free_input_bytes: v as u32,
                });
                highest_seen = highest_seen.max(v);
            }
            let want = (i as u64 * 104_729) % 70_000;
            l.reserve(want);
            // invariants after every operation: no underflow (u64 can't go negative
            // here anyway), and credit never exceeds what was ever advertised
            assert!(l.available() <= highest_seen);
        }
        assert_eq!(l.counters().1, 1000); // every attempt counted
    }
}
