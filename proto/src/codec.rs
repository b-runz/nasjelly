//! Streaming encoder/decoder built on [`crate::frame`].
//!
//! Both sides are partial-read/write safe: the [`Encoder`] hands out complete frame
//! byte strings (and can write them through any `std::io::Write`, looping over short
//! writes), and the [`FrameDecoder`] buffers input and yields frames only when a full
//! one is present, no matter how the transport chunks its reads.

use std::io;

use crate::frame::{self, Frame, FrameError, FrameType, HEADER_LEN, MAGIC};

/// Hard ceiling on bytes the decoder will hold while waiting for the consumer to pull
/// frames. Legitimate backlog of several 64 KiB frames fits comfortably; anything
/// beyond this means the peer is flooding us (§9 defensive bound) and the buffer is
/// discarded with [`FrameError::StreamOverflow`]. Individual `feed` calls should stay
/// well below this.
pub const MAX_BUFFERED: usize = 4 * 1024 * 1024;

/// Counters kept by [`FrameDecoder`] for logging and session teardown decisions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecoderStats {
    /// Frames handed to the consumer.
    pub frames: u64,
    /// Malformed regions skipped by resynchronising to the next magic.
    pub resyncs: u64,
    /// Well-framed frames whose type byte is not in the frozen v1 set (skipped).
    pub unknown_types_skipped: u64,
}

/// Sequence-managed frame builder for one direction of the conversation.
///
/// Each [`Encoder::push`] stamps the current sequence number and increments it
/// (wrapping modulo 2^32 per §4.2). One encoder per ordered flow (e.g. one for
/// host→device `DATA_IN`, another for device→host `DATA_OUT`).
#[derive(Debug, Clone)]
pub struct Encoder {
    seq: u32,
}

impl Encoder {
    /// Encoder starting at sequence 0.
    pub fn new() -> Encoder {
        Encoder { seq: 0 }
    }

    /// Encoder starting at an arbitrary sequence (resume after device reset).
    pub fn with_seq(seq: u32) -> Encoder {
        Encoder { seq }
    }

    /// The sequence number the next pushed frame will carry.
    pub fn next_seq(&self) -> u32 {
        self.seq
    }

    /// Build a frame with the current sequence, then advance it. Errors (never panics)
    /// if the payload exceeds [`crate::frame::MAX_PAYLOAD`] or flags would be non-zero.
    pub fn push(&mut self, ty: FrameType, payload: &[u8]) -> Result<Vec<u8>, FrameError> {
        let bytes = frame::frame_bytes(ty, 0, self.seq, payload)?;
        self.seq = self.seq.wrapping_add(1);
        Ok(bytes)
    }

    /// Build and fully write one frame to `w`. Short writes are handled (write loop);
    /// framing errors are mapped to `io::ErrorKind::InvalidInput`.
    pub fn write_to<W: io::Write>(
        &mut self,
        w: &mut W,
        ty: FrameType,
        payload: &[u8],
    ) -> io::Result<()> {
        let bytes = self
            .push(ty, payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        write_all(w, &bytes)
    }
}

impl Default for Encoder {
    fn default() -> Self {
        Encoder::new()
    }
}

/// Write the whole buffer, tolerating short writes (a USB bulk transfer may accept
/// fewer bytes than requested; `io::Write` implementations must keep going).
fn write_all<W: io::Write>(w: &mut W, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match w.write(buf)? {
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "write returned Ok(0)",
                ));
            }
            n => buf = &buf[n..],
        }
    }
    Ok(())
}

/// Streaming frame decoder. Feed transport reads with [`FrameDecoder::feed`] (any
/// chunk sizes, including single bytes and mid-frame splits) and pull complete frames
/// with [`FrameDecoder::next_frame`].
///
/// Defensive behaviour (§9):
/// - A header claiming `len > MAX_PAYLOAD` is rejected immediately without waiting for
///   payload bytes that would never legitimately arrive.
/// - At any malformed region the decoder resynchronises forward to the next magic
///   instead of failing the whole stream; each skip is counted in
///   [`DecoderStats::resyncs`]. Callers should treat a rising resync count as a link
///   problem (H4 failover territory).
/// - Well-framed frames with unknown type bytes are skipped and counted; their length
///   was validated, so skipping cannot desynchronise the stream.
/// - If more than [`MAX_BUFFERED`] bytes pile up undecoded, the buffer is discarded and
///   [`FrameError::StreamOverflow`] is returned once.
/// - No input path can panic.
#[derive(Debug)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    /// Read cursor into `buf`; everything before it has been consumed.
    start: usize,
    stats: DecoderStats,
    overflowed: bool,
}

impl FrameDecoder {
    pub fn new() -> FrameDecoder {
        FrameDecoder {
            buf: Vec::new(),
            start: 0,
            stats: DecoderStats::default(),
            overflowed: false,
        }
    }

    /// Append bytes received from the transport. Cheap; does not parse.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn stats(&self) -> &DecoderStats {
        &self.stats
    }

    /// Bytes buffered but not yet delivered as frames.
    pub fn buffered(&self) -> usize {
        self.buf.len() - self.start
    }

    /// Returns the next complete frame, or `None` if more data is needed. Consumes the
    /// frame from the internal buffer on success. See the struct docs for the error
    /// semantics ([`FrameError::StreamOverflow`] is the only variant surfaced here;
    /// other malformations are recovered from via resync).
    pub fn next_frame(&mut self) -> Result<Option<Frame>, FrameError> {
        loop {
            if self.buffered() == 0 {
                self.compact();
                return Ok(None);
            }
            if self.buffered() > MAX_BUFFERED {
                // Adversarial flood or a stalled consumer: drop everything we hold.
                self.buf.clear();
                self.start = 0;
                self.overflowed = true;
                return Err(FrameError::StreamOverflow);
            }
            let avail = &self.buf[self.start..];
            match frame::parse_header(avail) {
                Err(FrameError::Truncated) => return Ok(None),
                Err(_) => {
                    // Position 0 is not a usable frame start (bad magic/version/flags/
                    // oversized len/unknown-but-unparseable): resync past it.
                    self.resync();
                }
                Ok((ty_raw, flags, seq, len)) => {
                    let total = HEADER_LEN + len as usize;
                    if avail.len() < total {
                        return Ok(None); // payload still in flight
                    }
                    let payload = bytes::Bytes::copy_from_slice(&avail[HEADER_LEN..total]);
                    self.consume(total);
                    match FrameType::from_u8(ty_raw) {
                        Some(ty) => {
                            self.stats.frames += 1;
                            return Ok(Some(Frame {
                                ty,
                                flags,
                                seq,
                                payload,
                            }));
                        }
                        None => {
                            // Well-framed but not in the frozen v1 type set: skip by
                            // the validated length (safer than resyncing, whose magic
                            // scan could land inside this frame's payload) and count.
                            self.stats.unknown_types_skipped += 1;
                        }
                    }
                }
            }
        }
    }

    /// Drop bytes up to (and including) the next magic occurrence at offset ≥ 1, or
    /// collapse the buffer to its last byte when no magic is present (that byte could
    /// still start a magic). Guarantees forward progress for [`Self::next_frame`].
    fn resync(&mut self) {
        let avail = &self.buf[self.start..];
        debug_assert!(!avail.is_empty());
        let tail = &avail[1..];
        match find_magic(tail) {
            Some(i) => {
                self.start += 1 + i;
                self.stats.resyncs += 1;
            }
            None => {
                let keep = avail.last() == Some(&MAGIC[0]);
                self.start += avail.len().saturating_sub(usize::from(keep));
                self.stats.resyncs += 1;
            }
        }
        if self.start >= self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
    }

    fn consume(&mut self, n: usize) {
        self.start += n;
        self.compact();
    }

    fn compact(&mut self) {
        if self.start > 0 && (self.start >= self.buf.len() || self.start >= 8192) {
            self.buf.drain(..self.start);
            self.start = 0;
        }
    }

    /// True once [`FrameError::StreamOverflow`] has been reported (sticky flag so the
    /// transport can log it exactly once per session).
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }
}

impl Default for FrameDecoder {
    fn default() -> Self {
        FrameDecoder::new()
    }
}

fn find_magic(haystack: &[u8]) -> Option<usize> {
    if haystack.len() < 2 {
        return None;
    }
    let mut i = 0;
    while i + 1 < haystack.len() {
        if haystack[i] == MAGIC[0] && haystack[i + 1] == MAGIC[1] {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{MAX_PAYLOAD, VERSION};

    /// Writer that accepts at most `chunk` bytes per call, to exercise short-write loops.
    struct ChunkWriter {
        chunk: usize,
        out: Vec<u8>,
    }

    impl io::Write for ChunkWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = buf.len().min(self.chunk);
            self.out.extend_from_slice(&buf[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Deterministic LCG so fuzz-style tests are reproducible without a rand dep.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 11
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
    }

    #[test]
    fn encoder_increments_and_wraps_seq() {
        let mut enc = Encoder::with_seq(u32::MAX - 1);
        let a = enc.push(FrameType::DataIn, b"one").unwrap();
        let b = enc.push(FrameType::DataIn, b"two").unwrap();
        assert_eq!(u32::from_be_bytes([a[6], a[7], a[8], a[9]]), u32::MAX - 1);
        assert_eq!(u32::from_be_bytes([b[6], b[7], b[8], b[9]]), u32::MAX);
        let c = enc.push(FrameType::Eod, b"").unwrap();
        assert_eq!(enc.next_seq(), 1); // wrapped past zero already
        assert_eq!(u32::from_be_bytes([c[6], c[7], c[8], c[9]]), 0);
    }

    #[test]
    fn write_to_survives_short_writes() {
        let mut enc = Encoder::new();
        // accepts at most 3 bytes per call: forces the write loop to iterate
        let mut w = ChunkWriter {
            chunk: 3,
            out: Vec::new(),
        };
        enc.write_to(&mut w, FrameType::DataOut, &[0u8; 100])
            .unwrap();
        assert_eq!(w.out.len(), HEADER_LEN + 100);
        assert_eq!(&w.out[HEADER_LEN..], &[0u8; 100][..]);
        // a writer that accepts nothing must surface WriteZero, not spin forever
        let mut w0 = ChunkWriter {
            chunk: 0,
            out: Vec::new(),
        };
        assert!(enc.write_to(&mut w0, FrameType::Flush, b"").is_err());
    }

    #[test]
    fn decoder_byte_at_a_time_yields_identical_frames() {
        let mut enc = Encoder::new();
        let big = vec![7u8; MAX_PAYLOAD];
        let payloads: Vec<&[u8]> = vec![b"", b"x", &big, b"tail"];
        let mut wire = Vec::new();
        for p in payloads.iter().copied() {
            wire.extend_from_slice(&enc.push(FrameType::DataIn, p).unwrap());
        }
        let mut dec = FrameDecoder::new();
        let mut got = Vec::new();
        for byte in &wire {
            dec.feed(std::slice::from_ref(byte));
            while let Some(f) = dec.next_frame().unwrap() {
                got.push(f);
            }
        }
        assert_eq!(got.len(), payloads.len());
        for (f, p) in got.iter().zip(&payloads) {
            assert_eq!(f.ty, FrameType::DataIn);
            assert_eq!(&f.payload[..], *p);
        }
        // seqs assigned in order
        let seqs: Vec<u32> = got.iter().map(|f| f.seq).collect();
        assert_eq!(seqs, vec![0, 1, 2, 3]);
        assert_eq!(dec.stats().frames, 4);
        assert_eq!(dec.buffered(), 0);
    }

    #[test]
    fn garbage_before_a_good_frame_is_resynced() {
        let mut enc = Encoder::new();
        let mut wire = b"total junk here, no magic anywhere".to_vec();
        wire.extend_from_slice(&enc.push(FrameType::Stat, b"\0\0\0\x10").unwrap());
        wire.extend_from_slice(&enc.push(FrameType::Eod, b"").unwrap());
        let mut dec = FrameDecoder::new();
        dec.feed(&wire);
        let f1 = dec.next_frame().unwrap().expect("stat frame");
        assert_eq!(f1.ty, FrameType::Stat);
        assert_eq!(f1.seq, 0); // encoder seq unaffected by decoder resync
        let f2 = dec.next_frame().unwrap().expect("eod frame");
        assert_eq!(f2.ty, FrameType::Eod);
        assert!(dec.next_frame().unwrap().is_none());
        assert!(dec.stats().resyncs >= 1);
    }

    #[test]
    fn corrupt_headers_between_frames_do_not_lose_later_frames() {
        let mut enc = Encoder::new();
        let mut wire = enc.push(FrameType::DataIn, b"a").unwrap();
        // magic + wrong version + huge len: every flavour of hostile header
        let mut hostile = Vec::new();
        hostile.extend_from_slice(&MAGIC);
        hostile.push(9); // bad version
        hostile.extend_from_slice(&[0, 3, 0, 0, 0, 0, 0, 5]);
        hostile.extend_from_slice(&u32::MAX.to_be_bytes());
        wire.extend_from_slice(&hostile);
        wire.extend_from_slice(&enc.push(FrameType::DataIn, b"b").unwrap());
        // near-magic garbage
        wire.extend_from_slice(b"[N][X][N]");
        wire.extend_from_slice(&enc.push(FrameType::DataOut, b"c").unwrap());

        let mut dec = FrameDecoder::new();
        dec.feed(&wire);
        let mut seen = Vec::new();
        while let Some(f) = dec.next_frame().unwrap() {
            seen.push((f.ty, f.payload.to_vec()));
        }
        assert_eq!(
            seen,
            vec![
                (FrameType::DataIn, b"a".to_vec()),
                (FrameType::DataIn, b"b".to_vec()),
                (FrameType::DataOut, b"c".to_vec()),
            ]
        );
        assert!(dec.stats().resyncs >= 2);
    }

    #[test]
    fn unknown_type_with_valid_framing_is_skipped_and_counted() {
        let mut wire = Vec::new();
        // hand-built frame with type byte 0xFE but otherwise valid framing
        wire.extend_from_slice(&MAGIC);
        wire.push(VERSION);
        wire.push(0xFE);
        wire.extend_from_slice(&[
            0, 0, // flags
            0, 0, 0, 7, // seq
            0, 0, 0, 3,
        ]); // len
        wire.extend_from_slice(b"abc");
        let mut enc = Encoder::new();
        wire.extend_from_slice(&enc.push(FrameType::Eod, b"").unwrap());
        let mut dec = FrameDecoder::new();
        dec.feed(&wire);
        // the unknown frame is skipped inside the same call, so Eod comes out now
        let f = dec.next_frame().unwrap();
        assert_eq!(f.map(|f| f.ty), Some(FrameType::Eod));
        assert_eq!(dec.stats().unknown_types_skipped, 1);
        assert_eq!(dec.stats().frames, 1);
    }

    #[test]
    fn oversized_len_is_rejected_without_waiting_for_payload() {
        let mut dec = FrameDecoder::new();
        let mut bogus = frame::frame_bytes(FrameType::DataIn, 0, 0, b"").unwrap();
        bogus[10..14].copy_from_slice(&(MAX_PAYLOAD as u32 + 1).to_be_bytes());
        dec.feed(&bogus);
        // must not block waiting for 64Ki+1 payload bytes that will never come:
        // resync discards it and reports no frame.
        assert!(dec.next_frame().unwrap().is_none());
        assert!(dec.buffered() <= HEADER_LEN);
        assert!(dec.stats().resyncs >= 1);
    }

    #[test]
    fn multi_frame_backlog_under_the_cap_is_fine() {
        let mut enc = Encoder::new();
        let chunk = vec![0x5A; MAX_PAYLOAD];
        let mut wire = Vec::new();
        for _ in 0..40 {
            // 40 * 64KiB ≈ 2.5MiB < MAX_BUFFERED
            wire.extend_from_slice(&enc.push(FrameType::DataIn, &chunk).unwrap());
        }
        let mut dec = FrameDecoder::new();
        dec.feed(&wire);
        let mut n = 0;
        while let Some(f) = dec.next_frame().unwrap() {
            assert_eq!(f.payload_len(), MAX_PAYLOAD);
            n += 1;
        }
        assert_eq!(n, 40);
    }

    #[test]
    fn flood_beyond_the_cap_overflows_instead_of_growing_forever() {
        let mut dec = FrameDecoder::new();
        dec.feed(&vec![0xAB; MAX_BUFFERED + 4096]);
        assert_eq!(dec.next_frame(), Err(FrameError::StreamOverflow));
        assert!(dec.overflowed());
        // buffer was discarded; further feeding works normally
        assert_eq!(dec.buffered(), 0);
        let mut enc = Encoder::new();
        dec.feed(&enc.push(FrameType::Eod, b"").unwrap());
        assert_eq!(
            dec.next_frame().unwrap().map(|f| f.ty),
            Some(FrameType::Eod)
        );
    }

    fn pick_type(rng: &mut Lcg) -> FrameType {
        match rng.below(9) {
            0 => FrameType::CtrlReq,
            1 => FrameType::CtrlResp,
            2 => FrameType::DataIn,
            3 => FrameType::DataOut,
            4 => FrameType::Stat,
            5 => FrameType::Event,
            6 => FrameType::Seek,
            7 => FrameType::Flush,
            _ => FrameType::Eod,
        }
    }

    /// Randomly corrupt a frame: flip bytes, claim a hostile length, or truncate.
    fn mutate(f: &mut Vec<u8>, rng: &mut Lcg) {
        match rng.below(3) {
            0 => {
                for b in f.iter_mut() {
                    if rng.below(4) == 0 {
                        *b = rng.below(256) as u8;
                    }
                }
            }
            1 => {
                // hostile payload length claimed in the header (offset 10..14)
                f[10..14].copy_from_slice(&[0xFF_u8, 0xFF, 0xFF, 0xFF]);
            }
            _ => {
                let cut = rng.below(f.len() as u64 + 1) as usize;
                f.truncate(cut);
            }
        }
    }

    #[test]
    fn fuzz_random_streams_never_panic_and_always_terminate() {
        let mut rng = Lcg(0x0A1B_C0FF_EED1_0001);
        let mut enc = Encoder::new();
        for _round in 0..64 {
            // semi-random wire: intact frames, corrupted frames, garbage runs, near-miss magics
            let mut wire = Vec::new();
            let parts = 1 + rng.below(8);
            for _ in 0..parts {
                match rng.below(4) {
                    0 => {
                        let n = rng.below(300);
                        for _ in 0..n {
                            wire.push(rng.below(256) as u8);
                        }
                    }
                    1 => {
                        wire.push(b'N');
                        wire.push(rng.below(256) as u8);
                        if rng.below(2) == 0 {
                            wire.extend_from_slice(b"junk!");
                        }
                    }
                    2 => {
                        let len = rng.below(200) as usize;
                        let payload = vec![rng.below(256) as u8; len];
                        let mut f = enc.push(pick_type(&mut rng), &payload).unwrap();
                        mutate(&mut f, &mut rng);
                        wire.extend_from_slice(&f);
                    }
                    _ => {
                        let len = rng.below(200) as usize;
                        let payload = vec![rng.below(256) as u8; len];
                        wire.extend_from_slice(&enc.push(pick_type(&mut rng), &payload).unwrap());
                    }
                }
            }
            // feed in random chunk sizes; polling must always terminate and stay bounded
            let mut dec = FrameDecoder::new();
            let mut i = 0;
            let mut polls = 0u64;
            while i < wire.len() {
                let n = (1 + rng.below(64)) as usize;
                dec.feed(&wire[i..(i + n).min(wire.len())]);
                i += n;
                loop {
                    match dec.next_frame() {
                        Ok(Some(_)) => {
                            polls += 1;
                            assert!(polls < 100_000, "decoder did not make progress");
                        }
                        Ok(None) => break,
                        Err(FrameError::StreamOverflow) => break, // flood guard tripped: legal outcome
                        Err(e) => panic!("unexpected decode error on adversarial input: {e}"),
                    }
                }
                assert!(dec.buffered() <= MAX_BUFFERED);
            }
            while let Ok(Some(_)) = dec.next_frame() {
                polls += 1;
                assert!(polls < 100_000);
            }
        }
    }
}
