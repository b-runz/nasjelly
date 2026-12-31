//! Integration: push several MiB of source data through encode → (lossy, chopped,
//! corrupted delivery) → decode, and verify the recovery semantics the transport and
//! session layers rely on (§4.2 seq/duplicate/gap behaviour, §9 defensive parsing).
//!
//! The simulation is fully deterministic (fixed seeds, no rand crate): three frames
//! are destroyed in place, two frames are re-delivered right after their originals,
//! one garbage run is spliced in, and everything arrives in random-sized chunks.

use nasjelly_tc_proto::codec::{Encoder, FrameDecoder, MAX_BUFFERED};
use nasjelly_tc_proto::flow::{STAT_PAYLOAD_LEN, StatPayload};
use nasjelly_tc_proto::frame::{FrameType, MAX_PAYLOAD};
use nasjelly_tc_proto::seq::{SeqOutcome, SeqTracker};

const TOTAL: usize = 4 * 1024 * 1024; // 4 MiB of "source" bytes
const START_SEQ: u32 = 17; // non-zero base, to prove resume-from-arbitrary-seq works
/// Data-frame indexes whose bytes get destroyed on the wire.
const CORRUPT: &[usize] = &[10, 40, 70];
/// Data-frame indexes re-delivered verbatim right after the original.
const DUPLICATE: &[usize] = &[20, 50];

struct Rec {
    ty: FrameType,
    seq: u32,
    payload: Vec<u8>,
    /// Byte range of the *original* occurrence in the final wire.
    start: usize,
    len: usize,
    corrupt: bool,
    dup: bool,
}

/// Deterministic pseudo-random content; the mixing catches any offset misalignment.
fn content(n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| i.wrapping_mul(2654435761 >> if i % 3 == 0 { 8 } else { 3 }) as u8)
        .collect()
}

#[test]
fn pushes_megabytes_through_lossy_delivery_and_recovers() {
    // ---- build the source stream ----------------------------------------------
    let data = content(TOTAL);
    let mut enc = Encoder::with_seq(START_SEQ);
    let mut wire: Vec<u8> = Vec::with_capacity(TOTAL + 64 * 1024);
    let mut recs: Vec<Rec> = Vec::new();
    let mut garbage_after: Option<usize> = None;

    let mut pos = 0usize;
    let mut i = 0usize;
    while pos < data.len() {
        // varied frame sizes: small, medium, and near the 64 KiB ceiling
        let take = (data.len() - pos).min(1000 + (i * 7919) % 64_536);
        if i % 8 == 7 {
            // interleave a STAT credit report every eighth data frame
            let stat = StatPayload {
                free_input_bytes: (1024 + (i * 13) % 60_000) as u32,
            };
            let seq = enc.next_seq();
            let bytes = enc.push(FrameType::Stat, &stat.encode()).unwrap();
            let start = wire.len();
            wire.extend_from_slice(&bytes);
            recs.push(Rec {
                ty: FrameType::Stat,
                seq,
                payload: stat.encode(),
                start,
                len: bytes.len(),
                corrupt: false,
                dup: false,
            });
        }
        let payload = data[pos..pos + take].to_vec();
        let seq = enc.next_seq();
        let bytes = enc.push(FrameType::DataIn, &payload).unwrap();
        assert!(payload.len() <= MAX_PAYLOAD);
        let start = wire.len();
        wire.extend_from_slice(&bytes);
        let corrupt = CORRUPT.contains(&i);
        let dup = DUPLICATE.contains(&i);
        recs.push(Rec {
            ty: FrameType::DataIn,
            seq,
            payload,
            start,
            len: bytes.len(),
            corrupt,
            dup,
        });
        if dup {
            // re-delivery: the same frame bytes appear again immediately after
            wire.extend_from_slice(&bytes);
        }
        if i == 30 {
            // splice in a garbage run with no magic bytes in it
            garbage_after = Some(wire.len());
            for _ in 0..7 {
                wire.extend_from_slice(&[0xAA, 0xFB, 0x00, 0xC3, 0x9E]);
            }
        }
        pos += take;
        i += 1;
    }
    let n_data = i;
    assert!(
        n_data > *CORRUPT.iter().max().unwrap(),
        "test needs more frames than corrupt indexes"
    );
    // trailing EOD marks end of the host→device flow
    let eod_seq = enc.next_seq();
    let eod_bytes = enc.push(FrameType::Eod, b"").unwrap();
    let eod_start = wire.len();
    wire.extend_from_slice(&eod_bytes);
    recs.push(Rec {
        ty: FrameType::Eod,
        seq: eod_seq,
        payload: vec![],
        start: eod_start,
        len: eod_bytes.len(),
        corrupt: false,
        dup: false,
    });
    assert!(garbage_after.is_some());

    // destroy the chosen frames in place (0xAB carries no magic, so resync is exact)
    let mut corrupted_payload = 0usize;
    for r in recs.iter_mut().filter(|r| r.corrupt) {
        wire[r.start..r.start + r.len]
            .iter_mut()
            .for_each(|b| *b = 0xAB);
        corrupted_payload += r.payload.len();
    }

    // ---- expected outcomes, derived structurally ------------------------------
    // A destroyed frame simply never arrives; the next survivor reports a Gap covering
    // it. A re-delivered frame is seen twice: InOrder/Gap then Duplicate.
    let mut expected: Vec<(u32, SeqOutcome)> = Vec::new();
    let mut gap_pending = 0u32;
    for r in &recs {
        if r.corrupt {
            gap_pending += 1;
            continue;
        }
        expected.push((
            r.seq,
            if gap_pending > 0 {
                let o = SeqOutcome::Gap {
                    missed: gap_pending,
                };
                gap_pending = 0;
                o
            } else {
                SeqOutcome::InOrder
            },
        ));
        if r.dup {
            expected.push((r.seq, SeqOutcome::Duplicate));
        }
    }
    assert_eq!(gap_pending, 0, "every gap must be closed by a survivor");

    // ---- deliver in random-sized chunks and decode ----------------------------
    let mut seed: u64 = 0x5EED_1234_ABCD_0001;
    let mut next_rand = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        seed >> 33
    };
    let mut dec = FrameDecoder::new();
    let mut tracker = SeqTracker::new(START_SEQ);
    let mut actual: Vec<(u32, SeqOutcome)> = Vec::new();
    let mut decoded = Vec::new();
    let mut p = 0usize;
    while p < wire.len() {
        let n = (1 + next_rand() % 300) as usize;
        dec.feed(&wire[p..(p + n).min(wire.len())]);
        p += n;
        loop {
            match dec.next_frame() {
                Ok(Some(f)) => {
                    let outcome = tracker.observe(f.seq);
                    actual.push((f.seq, outcome));
                    decoded.push(f);
                    assert!(dec.buffered() <= MAX_BUFFERED);
                }
                Ok(None) => break,
                Err(e) => panic!("unexpected decoder error on the simulated wire: {e}"),
            }
        }
    }
    while let Ok(Some(f)) = dec.next_frame() {
        let outcome = tracker.observe(f.seq);
        actual.push((f.seq, outcome));
        decoded.push(f);
    }

    // ---- verify recovery semantics --------------------------------------------
    // 1. Exactly the surviving frames arrived, classified exactly as predicted.
    assert_eq!(
        actual, expected,
        "decoded stream must match the structural expectation"
    );
    assert_eq!(decoded.len(), expected.len());

    // 2. Every decoded frame carries the payload and type its recorder recorded.
    let by_seq: std::collections::HashMap<u32, &Rec> = recs.iter().map(|r| (r.seq, r)).collect();
    let mut recovered_data_bytes = 0usize;
    let mut seen_eod = 0;
    for f in &decoded {
        let r = by_seq
            .get(&f.seq)
            .unwrap_or_else(|| panic!("decoded unknown seq {}", f.seq));
        assert_eq!(f.ty, r.ty, "seq {} type mismatch", f.seq);
        assert_eq!(
            f.payload.as_ref(),
            r.payload.as_slice(),
            "seq {} payload mismatch",
            f.seq
        );
        if f.ty == FrameType::Eod {
            seen_eod += 1;
        }
    }
    // distinct-seq DATA_IN bytes == everything except the destroyed frames
    let mut seen_seqs = std::collections::HashSet::new();
    for f in decoded.iter().filter(|f| f.ty == FrameType::DataIn) {
        if seen_seqs.insert(f.seq) {
            recovered_data_bytes += f.payload.len();
        }
    }
    assert_eq!(recovered_data_bytes, TOTAL - corrupted_payload);
    assert_eq!(seen_eod, 1, "exactly one EOD");
    assert_eq!(
        decoded.last().map(|f| f.ty),
        Some(FrameType::Eod),
        "EOD arrives last"
    );

    // 3. Decoder health counters: all frames parsed, hostile regions resynced past.
    assert_eq!(dec.stats().frames, decoded.len() as u64);
    assert_eq!(dec.stats().unknown_types_skipped, 0);
    assert!(
        dec.stats().resyncs >= CORRUPT.len() as u64 + 1,
        "expected a resync per destroyed frame plus the garbage run, got {:?}",
        dec.stats()
    );
    assert!(!dec.overflowed());

    // 4. Sequence tracker summary agrees with the injection plan.
    let (in_order, dups, stale, gaps) = tracker.counts();
    assert_eq!(dups, DUPLICATE.len() as u64);
    assert_eq!(gaps, CORRUPT.len() as u64);
    assert_eq!(stale, 0);
    assert_eq!(in_order + gaps, decoded.len() as u64 - dups);

    // ---- phase 2: the very same wire, one byte at a time ----------------------
    let mut dec2 = FrameDecoder::new();
    let mut decoded2 = Vec::new();
    for b in &wire {
        dec2.feed(std::slice::from_ref(b));
        while let Some(f) = dec2.next_frame().unwrap() {
            decoded2.push(f);
        }
    }
    assert_eq!(
        decoded2, decoded,
        "delivery segmentation must not change results"
    );
}

#[test]
fn stat_payloads_survive_the_wire_intact() {
    // focused check that STAT frames (the flow-control carrier) round-trip through the
    // full frame pipeline at every legal payload boundary
    let mut enc = Encoder::new();
    let mut wire = Vec::new();
    let mut expected = Vec::new();
    for v in [0u32, 1, 1024, 65_535, u32::MAX] {
        let s = StatPayload {
            free_input_bytes: v,
        };
        let bytes = s.encode();
        assert_eq!(bytes.len(), STAT_PAYLOAD_LEN);
        wire.extend_from_slice(&enc.push(FrameType::Stat, &bytes).unwrap());
        expected.push(v);
    }
    let mut dec = FrameDecoder::new();
    dec.feed(&wire);
    let mut got = Vec::new();
    while let Some(f) = dec.next_frame().unwrap() {
        assert_eq!(f.ty, FrameType::Stat);
        got.push(StatPayload::decode(&f.payload).unwrap().free_input_bytes);
    }
    assert_eq!(got, expected);
}
