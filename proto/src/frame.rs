//! §4.2 frame format: constants, frame types, header build/parse.

use bytes::Bytes;
use std::fmt;

/// First two bytes of every frame: `NJ` for **N**as**J**elly transcode.
pub const MAGIC: [u8; 2] = [b'N', b'J'];
/// Protocol version implemented by this crate. Frozen at 1 (§11/D3); bump only with a
/// coordinated change on both sides.
pub const VERSION: u8 = 1;
/// Fixed header size: magic(2) + version(1) + type(1) + flags(2) + seq(4) + len(4).
pub const HEADER_LEN: usize = 14;
/// Payload ceiling per frame per §4.2 (≤ 64 KiB). Anything larger must be split into
/// multiple frames by the sender; the receiver rejects any header claiming more.
pub const MAX_PAYLOAD: usize = 64 * 1024;

/// Frame type byte values. The mapping is part of the frozen v1 wire format — do not
/// renumber. See the table in the crate docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameType {
    /// Host→device: job control request (JSON payload).
    CtrlReq = 0x01,
    /// Device→host: job control response (JSON payload).
    CtrlResp = 0x02,
    /// Host→device: source bytes.
    DataIn = 0x03,
    /// Device→host: transcoded bytes.
    DataOut = 0x04,
    /// Device→host: ring-buffer credit report ([`crate::flow::StatPayload`]).
    Stat = 0x05,
    /// Device→host: asynchronous event (JSON payload, opaque in v1).
    Event = 0x06,
    /// Host→device: seek within the current source (JSON payload).
    Seek = 0x07,
    /// Host→device: discard queued input for the current session.
    Flush = 0x08,
    /// Either direction: end of data for the current flow.
    Eod = 0x09,
}

impl FrameType {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// `None` for bytes outside the frozen v1 set — parsers must reject those (§9).
    pub fn from_u8(v: u8) -> Option<FrameType> {
        match v {
            0x01 => Some(FrameType::CtrlReq),
            0x02 => Some(FrameType::CtrlResp),
            0x03 => Some(FrameType::DataIn),
            0x04 => Some(FrameType::DataOut),
            0x05 => Some(FrameType::Stat),
            0x06 => Some(FrameType::Event),
            0x07 => Some(FrameType::Seek),
            0x08 => Some(FrameType::Flush),
            0x09 => Some(FrameType::Eod),
            _ => None,
        }
    }

    /// Stable protocol name, used in logs and error messages.
    pub fn name(self) -> &'static str {
        match self {
            FrameType::CtrlReq => "CTRL_REQ",
            FrameType::CtrlResp => "CTRL_RESP",
            FrameType::DataIn => "DATA_IN",
            FrameType::DataOut => "DATA_OUT",
            FrameType::Stat => "STAT",
            FrameType::Event => "EVENT",
            FrameType::Seek => "SEEK",
            FrameType::Flush => "FLUSH",
            FrameType::Eod => "EOD",
        }
    }
}

impl fmt::Display for FrameType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Why a byte stream cannot yield a valid frame here. All variants are recoverable by
/// the caller (resync or teardown); none indicates a bug in this crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    /// Bytes where the magic should be.
    BadMagic,
    /// Version byte other than [`VERSION`].
    UnsupportedVersion(u8),
    /// Flags bit set; v1 reserves all flag bits to zero.
    NonzeroFlags(u16),
    /// Header claims a payload larger than [`MAX_PAYLOAD`].
    PayloadTooLarge(u32),
    /// Fewer than [`HEADER_LEN`] bytes available; try again after more data arrives.
    Truncated,
    /// Buffered far more data than any legal frame without the consumer keeping up
    /// (adversarial flood guard). The decoder buffer has been discarded.
    StreamOverflow,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::BadMagic => write!(f, "bad frame magic"),
            FrameError::UnsupportedVersion(v) => write!(f, "unsupported protocol version {v}"),
            FrameError::NonzeroFlags(n) => write!(f, "reserved flags bit set ({n:#06x})"),
            FrameError::PayloadTooLarge(l) => write!(f, "payload length {l} exceeds {MAX_PAYLOAD}"),
            FrameError::Truncated => write!(f, "truncated frame"),
            FrameError::StreamOverflow => write!(f, "input stream overflow"),
        }
    }
}

impl std::error::Error for FrameError {}

/// A parsed frame. `version` is validated at parse time and always [`VERSION`] here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub ty: FrameType,
    /// Always 0 in v1; kept so future versions can add flags without a layout change.
    pub flags: u16,
    pub seq: u32,
    pub payload: Bytes,
}

impl Frame {
    pub fn new(ty: FrameType, seq: u32, payload: impl Into<Bytes>) -> Frame {
        Frame {
            ty,
            flags: 0,
            seq,
            payload: payload.into(),
        }
    }

    pub fn payload_len(&self) -> usize {
        self.payload.len()
    }
}

/// Serialise a complete frame. Returns [`FrameError::PayloadTooLarge`] /
/// [`FrameError::NonzeroFlags`] instead of panicking, so senders get the same
/// defensive guarantees as receivers.
pub fn frame_bytes(
    ty: FrameType,
    flags: u16,
    seq: u32,
    payload: &[u8],
) -> Result<Vec<u8>, FrameError> {
    if flags != 0 {
        return Err(FrameError::NonzeroFlags(flags));
    }
    if payload.len() > MAX_PAYLOAD {
        return Err(FrameError::PayloadTooLarge(payload.len() as u32));
    }
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&MAGIC);
    out.push(VERSION);
    out.push(ty.as_u8());
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Parse the fixed header at the front of `buf` (needs at least [`HEADER_LEN`] bytes)
/// and run every *structural* v1 validation on it: magic, version, reserved flags and
/// the payload bound. Does not look at payload bytes, and does not validate the type
/// byte against the frozen set — that byte is returned raw; callers check membership
/// with [`FrameType::from_u8`] (the decoder skips well-framed unknown types instead of
/// resyncing, which is safer when payloads may themselves contain magic bytes).
pub fn parse_header(buf: &[u8]) -> Result<(u8, u16, u32, u32), FrameError> {
    if buf.len() < HEADER_LEN {
        return Err(FrameError::Truncated);
    }
    if buf[0] != MAGIC[0] || buf[1] != MAGIC[1] {
        return Err(FrameError::BadMagic);
    }
    let version = buf[2];
    if version != VERSION {
        return Err(FrameError::UnsupportedVersion(version));
    }
    let ty_raw = buf[3];
    let flags = u16::from_be_bytes([buf[4], buf[5]]);
    if flags != 0 {
        return Err(FrameError::NonzeroFlags(flags));
    }
    let seq = u32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]);
    let len = u32::from_be_bytes([buf[10], buf[11], buf[12], buf[13]]);
    let len_usize = usize::try_from(len).map_err(|_| FrameError::PayloadTooLarge(len))?;
    if len_usize > MAX_PAYLOAD {
        return Err(FrameError::PayloadTooLarge(len));
    }
    Ok((ty_raw, flags, seq, len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_every_frame_type() {
        for t in [
            FrameType::CtrlReq,
            FrameType::CtrlResp,
            FrameType::DataIn,
            FrameType::DataOut,
            FrameType::Stat,
            FrameType::Event,
            FrameType::Seek,
            FrameType::Flush,
            FrameType::Eod,
        ] {
            let payload = vec![t.as_u8(); 7];
            let bytes = frame_bytes(t, 0, 0xDEAD_BEEF, &payload).unwrap();
            assert_eq!(&bytes[..2], &MAGIC);
            assert_eq!(bytes[2], VERSION);
            assert_eq!(bytes[3], t.as_u8());
            let (ty_raw, flags, seq, len) = parse_header(&bytes).unwrap();
            assert_eq!(FrameType::from_u8(ty_raw), Some(t));
            assert_eq!(flags, 0);
            assert_eq!(seq, 0xDEAD_BEEF);
            assert_eq!(len as usize, 7);
            assert_eq!(&bytes[HEADER_LEN..], &payload[..]);
        }
    }

    #[test]
    fn header_size_and_payload_bounds() {
        assert_eq!(HEADER_LEN, 14);
        assert_eq!(MAX_PAYLOAD, 65_536);
        // empty and maximal payloads are legal
        assert!(frame_bytes(FrameType::Flush, 0, 0, &[]).is_ok());
        assert!(frame_bytes(FrameType::DataIn, 0, 0, &vec![0xA5; MAX_PAYLOAD]).is_ok());
        // one byte over the ceiling is rejected, no panic
        assert_eq!(
            frame_bytes(FrameType::DataIn, 0, 0, &vec![0xA5; MAX_PAYLOAD + 1]),
            Err(FrameError::PayloadTooLarge(65_537))
        );
        // u32::MAX claimed length is rejected by the header check itself
        let mut bogus = frame_bytes(FrameType::DataIn, 0, 0, &[]).unwrap();
        bogus[10..14].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(
            parse_header(&bogus),
            Err(FrameError::PayloadTooLarge(u32::MAX))
        );
    }

    #[test]
    fn rejects_bad_magic_version_flags_and_unknown_type() {
        let good = frame_bytes(FrameType::DataIn, 0, 1, b"hello").unwrap();
        // magic
        let mut bad = good.clone();
        bad[0] = b'X';
        assert_eq!(parse_header(&bad), Err(FrameError::BadMagic));
        // version
        let mut bad = good.clone();
        bad[2] = VERSION + 1;
        assert_eq!(
            parse_header(&bad),
            Err(FrameError::UnsupportedVersion(VERSION + 1))
        );
        // reserved flags
        let mut bad = good.clone();
        bad[4] = 0x01;
        assert_eq!(parse_header(&bad), Err(FrameError::NonzeroFlags(0x0100)));
        // unknown type byte: structurally fine, parsed raw; membership checked separately
        let mut bad = good.clone();
        bad[3] = 0x7F;
        let (ty_raw, _, _, _) = parse_header(&bad).unwrap();
        assert_eq!(ty_raw, 0x7F);
        assert_eq!(FrameType::from_u8(0x7F), None);
        // and frame_bytes refuses to build them either
        assert_eq!(
            frame_bytes(FrameType::DataIn, 1, 0, b""),
            Err(FrameError::NonzeroFlags(1))
        );
    }

    #[test]
    fn truncated_header_is_reported_not_panicked() {
        let good = frame_bytes(FrameType::Stat, 0, 9, b"abcd").unwrap();
        for n in 0..HEADER_LEN - 1 {
            assert_eq!(parse_header(&good[..n]), Err(FrameError::Truncated));
        }
        assert_eq!(parse_header(&[]), Err(FrameError::Truncated));
    }

    #[test]
    fn frame_accessors() {
        let f = Frame::new(FrameType::DataOut, 3, Bytes::from_static(b"xyz"));
        assert_eq!(f.payload_len(), 3);
        assert_eq!(f.flags, 0);
        assert_eq!(FrameType::Eod.name(), "EOD");
        assert_eq!(FrameType::from_u8(0x00), None);
        assert_eq!(FrameType::from_u8(0xFF), None);
    }
}
