//! Wire framing for the nasjelly USB hardware-transcoding appliance.
//!
//! This crate implements §4.2 of `docs/plan-libusb-android-transcoding.md`. It is the
//! single authority for the wire format and is shared verbatim with the device-side
//! daemon (`nasjelly-tcd`, postmarket-pixel5 repo, step D3). The format is frozen at
//! version 1: any change to it requires bumping [`frame::VERSION`] and updating both
//! sides together.
//!
//! # Frame layout
//!
//! All integers are big-endian ("network order"). One frame on the wire:
//!
//! ```text
//! frame := magic(2) | version(1) | type(1) | flags(2) | seq(4) | len(4) | payload
//!            0x4E      0x01                  flags=0    seq     len     len bytes
//!            0x4A
//! ```
//!
//! The header is fixed at [`frame::HEADER_LEN`] (14) bytes. `len` is the payload
//! length and must be `<= [`frame::MAX_PAYLOAD`]` (64 KiB); larger payloads are split
//! across multiple frames (§4.2: "one frame per URB-sized chunk … multiple frames per
//! URB" — batching several frames into one USB transfer is a transport concern, see
//! [`crate::codec`]).
//!
//! # Frame types (frozen v1 values)
//!
//! | Type       | Value | Direction     | Meaning                                        |
//! |------------|-------|---------------|------------------------------------------------|
//! | `CTRL_REQ` | `0x01` | host→device  | job control request (payload: JSON, see below) |
//! | `CTRL_RESP`| `0x02` | device→host  | job control response (payload: JSON)           |
//! | `DATA_IN`  | `0x03` | host→device  | source bytes for the current session           |
//! | `DATA_OUT` | `0x04` | device→host  | transcoded bytes for the current session       |
//! | `STAT`     | `0x05` | device→host  | ring-buffer credit report (payload: [`flow::StatPayload`], 4 bytes) |
//! | `EVENT`    | `0x06` | device→host  | asynchronous event (payload: JSON, opaque in v1) |
//! | `SEEK`     | `0x07` | host→device  | seek within the current source (payload: JSON) |
//! | `FLUSH`    | `0x08` | host→device  | discard queued input for the current session   |
//! | `EOD`      | `0x09` | either       | end of data: host after last `DATA_IN`, device after last `DATA_OUT` |
//!
//! Unknown type bytes are handled defensively (§9): a header that is otherwise
//! well-framed but carries a type outside the frozen v1 set is *skipped by its
//! validated length* and counted (safer than resyncing, whose magic scan could land
//! inside that frame's payload); structurally invalid headers are rejected outright.
//! Evolution goes through the version field, not through smuggling new types into v1.
//!
//! # Control-plane payload convention
//!
//! `CTRL_REQ`, `CTRL_RESP`, `SEEK` and `EVENT` payloads are UTF-8 JSON objects whose
//! exact schemas are owned by the host application (H3) — this crate keeps them as
//! opaque bytes so the framing layer stays dumb (§4.2: "keep it dumb"). `STAT` is the
//! one payload type with a fixed binary layout here ([`flow::StatPayload`]).
//!
//! # Defensive parsing (§9)
//!
//! The USB endpoint is an attack surface on the host. [`codec::FrameDecoder`] therefore:
//!
//! - bounds-checks `len` against [`frame::MAX_PAYLOAD`] before waiting for payload
//!   bytes (a hostile length cannot make it allocate or buffer unboundedly),
//! - rejects bad magic, unsupported versions and non-zero flag bits,
//! - skips well-framed frames whose type byte is outside the frozen v1 set (counted),
//! - can resynchronise to the next magic after corrupt input instead of dying,
//! - never panics on adversarial input (see the fuzz-style tests).
//!
//! # Modules
//!
//! - [`frame`]: constants, [`frame::FrameType`], header/frame encode & parse.
//! - [`codec`]: [`codec::Encoder`] (sequence-managed frame builder) and
//!   [`codec::FrameDecoder`] (streaming, partial-read-safe decoder with resync).
//! - [`seq`]: [`seq::SeqTracker`] — duplicate detection and gap reporting across
//!   `u32` wrap-around, for resume after device reset.
//! - [`flow`]: [`flow::CreditLedger`] + [`flow::StatPayload`] — credit-based flow
//!   control; the host never overruns the device input queue.

pub mod codec;
pub mod flow;
pub mod frame;
pub mod seq;

pub use codec::{Encoder, FrameDecoder};
pub use frame::{Frame, FrameError, FrameType, HEADER_LEN, MAGIC, MAX_PAYLOAD, VERSION};
