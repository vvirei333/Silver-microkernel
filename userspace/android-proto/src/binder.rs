//! Binder-lite wire types for the Android personality.
//!
//! This is not the kernel binder driver: it is the transaction header that
//! `libbinder`-shaped callers will put inside a Silver framed transaction or
//! a shared buffer. The kernel never parses these bytes; an EL0 binder service
//! does. Keeping the header explicit lets the host tests pin the ABI before a
//! real `libbinder` shim is written.
//!
//! Layout (little endian, 20-byte header):
//!
//! ```text
//! 0  command     u32   Br/* or Bc/* command
//! 4  code        u32   transaction code
//! 8  flags       u32   TF_ONE_WAY and friends
//! 12 sender_pid  u32
//! 16 data_size   u32   inline payload length that follows the header
//! 20 offsets     u32   number of (member, target) pairs after the payload
//! 24 payload     ...   data_size bytes
//! ```
//!
//! Offsets are kept as a separate array of `(member, target)` pairs, matching
//! binder's `binder_size_t` semantics. A caller appends them after the payload
//! and announces their count in [`TxHeader::offsets`].

#![allow(dead_code)]

// The command words and transaction flags are the real Linux-binder uapi
// values, so a message can be moved between the framed transport and a future
// `BINDER_WRITE_READ` buffer without rewriting its header.
pub use crate::binder_uapi::{
    BC_REPLY, BC_TRANSACTION, BR_DEAD_REPLY, BR_FAILED_REPLY, BR_REPLY, BR_TRANSACTION,
    TF_ACCEPT_FDS, TF_ONE_WAY,
};

pub const HEADER_LEN: usize = 24;
pub const MAX_INLINE: usize = super::MAX_PAYLOAD - HEADER_LEN;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Error {
    ShortHeader,
    UnknownCommand,
    UnknownFlags,
    PayloadTooLarge,
    BadOffsets,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TxHeader {
    pub command: u32,
    pub code: u32,
    pub flags: u32,
    pub sender_pid: u32,
    pub data_size: u32,
    /// Number of `(member, target)` pairs appended after the payload.
    pub offsets: u32,
}

impl TxHeader {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut out = [0_u8; HEADER_LEN];
        out[0..4].copy_from_slice(&self.command.to_le_bytes());
        out[4..8].copy_from_slice(&self.code.to_le_bytes());
        out[8..12].copy_from_slice(&self.flags.to_le_bytes());
        out[12..16].copy_from_slice(&self.sender_pid.to_le_bytes());
        out[16..20].copy_from_slice(&self.data_size.to_le_bytes());
        out[20..24].copy_from_slice(&self.offsets.to_le_bytes());
        out
    }

    pub fn decode(input: &[u8]) -> Result<Self, Error> {
        if input.len() < HEADER_LEN {
            return Err(Error::ShortHeader);
        }
        let header = Self {
            command: u32::from_le_bytes([input[0], input[1], input[2], input[3]]),
            code: u32::from_le_bytes([input[4], input[5], input[6], input[7]]),
            flags: u32::from_le_bytes([input[8], input[9], input[10], input[11]]),
            sender_pid: u32::from_le_bytes([input[12], input[13], input[14], input[15]]),
            data_size: u32::from_le_bytes([input[16], input[17], input[18], input[19]]),
            offsets: u32::from_le_bytes([input[20], input[21], input[22], input[23]]),
        };
        header.validate()?;
        Ok(header)
    }

    pub fn validate(&self) -> Result<(), Error> {
        match self.command {
            BC_TRANSACTION | BC_REPLY | BR_TRANSACTION | BR_REPLY | BR_DEAD_REPLY
            | BR_FAILED_REPLY => {}
            _ => return Err(Error::UnknownCommand),
        }
        if self.flags & !(TF_ONE_WAY | TF_ACCEPT_FDS) != 0 {
            return Err(Error::UnknownFlags);
        }
        if self.data_size as usize > MAX_INLINE {
            return Err(Error::PayloadTooLarge);
        }
        Ok(())
    }

    pub fn oneway(&self) -> bool {
        self.flags & TF_ONE_WAY != 0
    }
}

/// One binder offset pair. `member` points at a `binder_uintptr_t` in the
/// payload, `target` at the handle value inside that member.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Offset {
    pub member: u32,
    pub target: u32,
}

impl Offset {
    pub const LEN: usize = 8;

    pub fn encode(self) -> [u8; Self::LEN] {
        let mut out = [0_u8; Self::LEN];
        out[0..4].copy_from_slice(&self.member.to_le_bytes());
        out[4..8].copy_from_slice(&self.target.to_le_bytes());
        out
    }

    pub fn decode(input: &[u8]) -> Option<Self> {
        if input.len() < Self::LEN {
            return None;
        }
        Some(Self {
            member: u32::from_le_bytes([input[0], input[1], input[2], input[3]]),
            target: u32::from_le_bytes([input[4], input[5], input[6], input[7]]),
        })
    }
}

/// Validates an offsets array against the payload it describes. Every member
/// and target must point at a 4-byte handle inside the parcel; anything else
/// is refused instead of being masked or clamped.
pub fn validate_offsets(payload: &[u8], bytes: &[u8]) -> Result<(), Error> {
    if bytes.len() % Offset::LEN != 0 {
        return Err(Error::BadOffsets);
    }
    for chunk in bytes.chunks_exact(Offset::LEN) {
        let offset = Offset::decode(chunk).ok_or(Error::BadOffsets)?;
        for field in [offset.member, offset.target] {
            let end = (field as usize).checked_add(4).ok_or(Error::BadOffsets)?;
            if end > payload.len() {
                return Err(Error::BadOffsets);
            }
        }
    }
    Ok(())
}

/// Total encoded length for a header: header, inline payload and offsets.
pub fn message_len(header: &TxHeader) -> Option<usize> {
    header
        .data_size
        .checked_add(header.offsets.saturating_mul(Offset::LEN as u32))
        .map(|extra| HEADER_LEN + extra as usize)
}

/// Builds a complete binder-lite message: header, payload, offsets. Returns
/// the total length written into `out`.
pub fn encode(
    header: TxHeader,
    payload: &[u8],
    offsets: &[Offset],
    out: &mut [u8],
) -> Result<usize, Error> {
    let mut header = header;
    if payload.len() > MAX_INLINE {
        return Err(Error::PayloadTooLarge);
    }
    header.data_size = payload.len() as u32;
    header.offsets = offsets.len() as u32;
    let total = HEADER_LEN + payload.len() + offsets.len() * Offset::LEN;
    if total > out.len() || offsets.len() * Offset::LEN > u16::MAX as usize {
        return Err(Error::BadOffsets);
    }
    header.validate()?;
    out[..HEADER_LEN].copy_from_slice(&header.encode());
    out[HEADER_LEN..HEADER_LEN + payload.len()].copy_from_slice(payload);
    let mut cursor = HEADER_LEN + payload.len();
    for offset in offsets {
        out[cursor..cursor + Offset::LEN].copy_from_slice(&offset.encode());
        cursor += Offset::LEN;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip() {
        let header = TxHeader {
            command: BC_TRANSACTION,
            code: 7,
            flags: TF_ONE_WAY,
            sender_pid: 4242,
            data_size: 0,
            offsets: 0,
        };
        let decoded = TxHeader::decode(&header.encode()).unwrap();
        assert_eq!(decoded.command, BC_TRANSACTION);
        assert_eq!(decoded.code, 7);
        assert!(decoded.oneway());
    }

    #[test]
    fn message_with_offsets_roundtrip() {
        let header = TxHeader {
            command: BR_TRANSACTION,
            code: 1,
            flags: TF_ACCEPT_FDS,
            sender_pid: 9,
            data_size: 0,
            offsets: 0,
        };
        let payload = [1_u8, 2, 3, 4, 5];
        let offsets = [
            Offset { member: 8, target: 0 },
            Offset { member: 16, target: 4 },
        ];
        let mut out = [0_u8; 128];
        let total = encode(header, &payload, &offsets, &mut out).unwrap();
        assert_eq!(total, HEADER_LEN + 5 + 2 * Offset::LEN);
        let decoded = TxHeader::decode(&out[..HEADER_LEN]).unwrap();
        assert_eq!(decoded.data_size, 5);
        assert_eq!(decoded.offsets, 2);
        assert_eq!(&out[HEADER_LEN..HEADER_LEN + 5], &payload);
        let first = Offset::decode(&out[HEADER_LEN + 5..]).unwrap();
        assert_eq!(first, offsets[0]);
    }

    #[test]
    fn rejects_bad_command_and_flags() {
        let mut header = TxHeader {
            command: 0,
            code: 0,
            flags: 0,
            sender_pid: 0,
            data_size: 0,
            offsets: 0,
        };
        assert_eq!(header.validate().unwrap_err(), Error::UnknownCommand);
        header.command = BC_REPLY;
        header.flags = 0x8000_0000;
        assert_eq!(header.validate().unwrap_err(), Error::UnknownFlags);
    }

    #[test]
    fn rejects_oversize_payload() {
        let header = TxHeader {
            command: BC_TRANSACTION,
            code: 0,
            flags: 0,
            sender_pid: 0,
            data_size: 0,
            offsets: 0,
        };
        let payload = [0_u8; MAX_INLINE + 1];
        let mut out = [0_u8; super::super::MAX_PAYLOAD + 32];
        assert_eq!(
            encode(header, &payload, &[], &mut out).unwrap_err(),
            Error::PayloadTooLarge
        );
    }

    #[test]
    fn offsets_stay_inside_payload() {
        let payload = [0_u8; 16];
        let good = Offset { member: 4, target: 12 }.encode();
        assert!(validate_offsets(&payload, &good).is_ok());
        let bad_member = Offset { member: 14, target: 0 }.encode();
        assert_eq!(
            validate_offsets(&payload, &bad_member).unwrap_err(),
            Error::BadOffsets
        );
        let bad_target = Offset { member: 0, target: 13 }.encode();
        assert_eq!(
            validate_offsets(&payload, &bad_target).unwrap_err(),
            Error::BadOffsets
        );
        assert_eq!(
            validate_offsets(&payload, &[0_u8; 3]).unwrap_err(),
            Error::BadOffsets
        );
    }

    #[test]
    fn rejects_short_header() {
        assert_eq!(TxHeader::decode(&[0_u8; 4]).unwrap_err(), Error::ShortHeader);
    }
}
