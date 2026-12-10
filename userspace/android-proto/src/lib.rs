//! Wire protocol for the Android personality skeleton.
//!
//! The Silver kernel knows nothing about Android. This crate defines the
//! framing that an Android personality speaks over the native mailbox IPC:
//! a transaction is split into fixed 32-byte frames, because that is the
//! payload size of a native [`Message`]. Chunking keeps the protocol inside
//! the existing ABI and gives a later shared-memory transport the same
//! transaction identifiers.
//!
//! The crate is `no_std` so the userspace image can link it, and it has no
//! target-specific code, so the encoder/decoder and the reassembler run under
//! host `cargo test`.
//!
//! Frame layout (little endian):
//!
//! ```text
//! 0  magic      u8   0xA7
//! 1  version    u8   1
//! 2  kind       u8   Kind
//! 3  flags      u8   reserved, zero
//! 4  txn        u32  transaction id
//! 8  total      u32  total payload length
//! 12 offset     u32  byte offset of this chunk
//! 16 data       16 bytes
//! ```

#![no_std]

pub mod binder;
pub mod aosp;
pub mod binder_uapi;
pub mod broker;

pub const MAGIC: u8 = 0xA7;
pub const VERSION: u8 = 1;
pub const FRAME_LEN: usize = 32;
pub const HEADER_LEN: usize = 16;
pub const CHUNK_LEN: usize = FRAME_LEN - HEADER_LEN;
/// Largest payload the skeleton reassembles. Real binder transactions grow
/// with a shared buffer; the limit is here so the skeleton fails closed.
pub const MAX_PAYLOAD: usize = 512;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Kind {
    Hello = 1,
    Register = 2,
    Lookup = 3,
    Unregister = 4,
    Transact = 5,
    Reply = 6,
    Error = 7,
    /// A transaction whose payload lives in a shared buffer instead of the
    /// frame stream. The header carries the buffer's physical address and
    /// length; framing still carries the transaction itself.
    TransactShared = 8,
    /// A transaction that also names a capability the caller delegated to the
    /// service. The service resolves it through `SYS_CAP_FIND`; nothing about
    /// the capability is trusted from the wire.
    TransactHandle = 9,
    /// Ask the manager's heap for a shared buffer. The manager owns the DMA
    /// run; the client receives a lease for the returned range.
    AllocBuffer = 10,
    /// A binder-lite message (`android_proto::binder`) carried inline.
    Binder = 11,
}

impl Kind {
    pub fn from_u8(value: u8) -> Result<Self, Error> {
        match value {
            1 => Ok(Self::Hello),
            2 => Ok(Self::Register),
            3 => Ok(Self::Lookup),
            4 => Ok(Self::Unregister),
            5 => Ok(Self::Transact),
            6 => Ok(Self::Reply),
            7 => Ok(Self::Error),
            8 => Ok(Self::TransactShared),
            9 => Ok(Self::TransactHandle),
            10 => Ok(Self::AllocBuffer),
            11 => Ok(Self::Binder),
            _ => Err(Error::UnknownKind),
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Error {
    ShortFrame,
    BadMagic,
    BadVersion,
    UnknownKind,
    PayloadTooLarge,
    /// A chunk did not start where the previous one ended.
    OutOfOrder,
    /// A payload did not fit in [`MAX_PAYLOAD`].
    BufferFull,
    /// The frame announced a total smaller than the bytes it carries.
    Inconsistent,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Frame {
    pub kind: Kind,
    pub flags: u8,
    pub txn: u32,
    pub total: u32,
    pub offset: u32,
    pub data: [u8; CHUNK_LEN],
    pub data_len: u8,
}

impl Frame {
    pub fn encode(&self) -> [u8; FRAME_LEN] {
        let mut out = [0_u8; FRAME_LEN];
        out[0] = MAGIC;
        out[1] = VERSION;
        out[2] = self.kind as u8;
        out[3] = self.flags;
        out[4..8].copy_from_slice(&self.txn.to_le_bytes());
        out[8..12].copy_from_slice(&self.total.to_le_bytes());
        out[12..16].copy_from_slice(&self.offset.to_le_bytes());
        let len = self.data_len as usize;
        out[16..16 + len].copy_from_slice(&self.data[..len]);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() < FRAME_LEN {
            return Err(Error::ShortFrame);
        }
        if bytes[0] != MAGIC {
            return Err(Error::BadMagic);
        }
        if bytes[1] != VERSION {
            return Err(Error::BadVersion);
        }
        let kind = Kind::from_u8(bytes[2])?;
        let txn = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let total = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let offset = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        if offset > total {
            return Err(Error::Inconsistent);
        }
        let mut data = [0_u8; CHUNK_LEN];
        data.copy_from_slice(&bytes[16..FRAME_LEN]);
        let data_len = (total - offset) as usize;
        let data_len = if data_len > CHUNK_LEN { CHUNK_LEN } else { data_len } as u8;
        Ok(Self {
            kind,
            flags: bytes[3],
            txn,
            total,
            offset,
            data,
            data_len,
        })
    }
}

/// Builds the frame for `payload[offset..]`; returns the offset to use next.
/// `offset == total` produces an empty tail frame only when explicitly asked
/// for by a zero-length payload (the caller sends exactly one frame then).
pub fn next_frame(
    kind: Kind,
    txn: u32,
    payload: &[u8],
    offset: usize,
    out: &mut [u8; FRAME_LEN],
) -> Result<usize, Error> {
    if payload.len() > MAX_PAYLOAD {
        return Err(Error::PayloadTooLarge);
    }
    if offset > payload.len() {
        return Err(Error::OutOfOrder);
    }
    let remaining = payload.len() - offset;
    let data_len = if remaining > CHUNK_LEN { CHUNK_LEN } else { remaining };
    let mut data = [0_u8; CHUNK_LEN];
    data[..data_len].copy_from_slice(&payload[offset..offset + data_len]);
    let frame = Frame {
        kind,
        flags: 0,
        txn,
        total: payload.len() as u32,
        offset: offset as u32,
        data,
        data_len: data_len as u8,
    };
    *out = frame.encode();
    Ok(offset + data_len)
}

/// Reassembles chunks that arrive in order. Out-of-order or foreign
/// transactions are rejected instead of being buffered, so a bogus peer
/// cannot wedge the skeleton in half-built state.
pub struct Reassembler {
    buffer: [u8; MAX_PAYLOAD],
    len: usize,
    expected: u32,
    txn: u32,
    kind: Option<Kind>,
    active: bool,
}

impl Reassembler {
    pub const fn new() -> Self {
        Self {
            buffer: [0; MAX_PAYLOAD],
            len: 0,
            expected: 0,
            txn: 0,
            kind: None,
            active: false,
        }
    }

    /// Feeds one frame. Returns `Some((kind, txn))` when the payload is
    /// complete; call [`payload`](Self::payload) to read it.
    pub fn push(&mut self, frame: &Frame) -> Result<Option<(Kind, u32)>, Error> {
        if frame.total as usize > MAX_PAYLOAD {
            return Err(Error::BufferFull);
        }
        if !self.active {
            if frame.offset != 0 {
                return Err(Error::OutOfOrder);
            }
            self.len = 0;
            self.txn = frame.txn;
            self.expected = frame.total;
            self.kind = Some(frame.kind);
            self.active = true;
        } else {
            if frame.txn != self.txn {
                return Err(Error::OutOfOrder);
            }
            if frame.total != self.expected {
                return Err(Error::Inconsistent);
            }
            if frame.offset as usize != self.len {
                return Err(Error::OutOfOrder);
            }
        }
        let len = frame.data_len as usize;
        let end = self.len + len;
        if end > MAX_PAYLOAD {
            return Err(Error::BufferFull);
        }
        self.buffer[self.len..end].copy_from_slice(&frame.data[..len]);
        self.len = end;
        if self.len == self.expected as usize {
            // Keep `len` so `payload()` stays readable after completion; the
            // next transaction resets it when its first chunk arrives.
            let kind = self.kind.unwrap_or(frame.kind);
            self.active = false;
            self.expected = 0;
            self.kind = None;
            return Ok(Some((kind, self.txn)));
        }
        Ok(None)
    }

    pub fn payload(&self) -> &[u8] {
        &self.buffer[..self.len]
    }
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new()
    }
}

/// One in-flight relayed transaction: a client's request waiting for the
/// target service to answer through the manager.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Relay {
    pub sm_txn: u32,
    pub caller: u64,
    pub caller_txn: u32,
    pub target: u64,
}

pub const MAX_RELAYS: usize = 16;

/// Tracks relayed transactions. The manager allocates its own transaction id
/// (`sm_txn`) so two clients may reuse the same caller-side id without
/// colliding; on the way back only `(sender, sm_txn)` identifies a relay.
pub struct RelayTable {
    entries: [Option<Relay>; MAX_RELAYS],
    next: u32,
}

impl RelayTable {
    pub const fn new() -> Self {
        Self {
            entries: [None; MAX_RELAYS],
            next: 1,
        }
    }

    pub fn begin(&mut self, caller: u64, caller_txn: u32, target: u64) -> Option<u32> {
        let slot = self.entries.iter().position(|entry| entry.is_none())?;
        let mut txn = self.next;
        while txn == 0
            || self
                .entries
                .iter()
                .any(|entry| matches!(entry, Some(relay) if relay.sm_txn == txn))
        {
            txn = txn.wrapping_add(1).max(1);
        }
        self.next = txn.wrapping_add(1).max(1);
        self.entries[slot] = Some(Relay {
            sm_txn: txn,
            caller,
            caller_txn,
            target,
        });
        Some(txn)
    }

    /// Removes the relay only when the answering task is the one it was
    /// created for. A service cannot answer somebody else's transaction.
    pub fn take(&mut self, sm_txn: u32, sender: u64) -> Option<Relay> {
        let index = self.entries.iter().position(|entry| {
            matches!(entry, Some(relay) if relay.sm_txn == sm_txn && relay.target == sender)
        })?;
        self.entries[index].take()
    }

    /// Drops every relay owned by a caller that exited, so its ids do not
    /// stay reserved and the table cannot fill with dead requests.
    pub fn cancel_caller(&mut self, caller: u64) {
        for entry in self.entries.iter_mut() {
            if matches!(entry, Some(relay) if relay.caller == caller) {
                *entry = None;
            }
        }
    }

    /// Drops one relay that failed to reach its target, so a send error does
    /// not leave the transaction id reserved.
    pub fn abort(&mut self, sm_txn: u32) {
        for entry in self.entries.iter_mut() {
            if matches!(entry, Some(relay) if relay.sm_txn == sm_txn) {
                *entry = None;
            }
        }
    }

    /// Drops relays whose caller is no longer alive. Called by the manager on
    /// every pass so a crashed client cannot pin relay slots.
    pub fn cancel_if(&mut self, alive: fn(u64) -> bool) {
        for entry in self.entries.iter_mut() {
            if matches!(entry, Some(relay) if !alive(relay.caller)) {
                *entry = None;
            }
        }
    }

    pub fn len(&self) -> usize {
        self.entries.iter().filter(|entry| entry.is_some()).count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for RelayTable {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-sender reassembly so interleaved clients cannot corrupt each other.
pub struct Inbox<const N: usize> {
    entries: [Option<(u64, Reassembler)>; N],
}

impl<const N: usize> Inbox<N> {
    pub const fn new() -> Self {
        Self {
            entries: [const { None }; N],
        }
    }

    pub fn slot(&mut self, sender: u64) -> Option<&mut Reassembler> {
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| matches!(entry, Some((id, _)) if *id == sender))
        {
            return self
                .entries[index]
                .as_mut()
                .map(|(_, reassembler)| reassembler);
        }
        let index = self.entries.iter().position(|entry| entry.is_none())?;
        self.entries[index] = Some((sender, Reassembler::new()));
        self.entries[index]
            .as_mut()
            .map(|(_, reassembler)| reassembler)
    }

    pub fn release(&mut self, sender: u64) {
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| matches!(entry, Some((id, _)) if *id == sender))
        {
            self.entries[index] = None;
        }
    }
}

impl<const N: usize> Default for Inbox<N> {
    fn default() -> Self {
        Self::new()
    }
}

pub fn put_u32(out: &mut [u8], value: u32) -> usize {
    out[..4].copy_from_slice(&value.to_le_bytes());
    4
}

pub fn get_u32(input: &[u8]) -> Option<u32> {
    if input.len() < 4 {
        return None;
    }
    Some(u32::from_le_bytes([input[0], input[1], input[2], input[3]]))
}

pub fn put_u64(out: &mut [u8], value: u64) -> usize {
    out[..8].copy_from_slice(&value.to_le_bytes());
    8
}

pub fn get_u64(input: &[u8]) -> Option<u64> {
    if input.len() < 8 {
        return None;
    }
    let mut bytes = [0_u8; 8];
    bytes.copy_from_slice(&input[..8]);
    Some(u64::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_roundtrip(total: usize) {
        let mut payload = [0_u8; MAX_PAYLOAD];
        for (index, byte) in payload[..total].iter_mut().enumerate() {
            *byte = index as u8;
        }
        let mut reassembler = Reassembler::new();
        let mut offset = 0;
        let mut done = None;
        while offset < total || (total == 0 && done.is_none()) {
            let mut bytes = [0_u8; FRAME_LEN];
            offset = next_frame(Kind::Transact, 7, &payload[..total], offset, &mut bytes).unwrap();
            let frame = Frame::decode(&bytes).unwrap();
            if let Some(result) = reassembler.push(&frame).unwrap() {
                done = Some(result);
            }
        }
        assert_eq!(done, Some((Kind::Transact, 7)));
        assert_eq!(reassembler.payload(), &payload[..total]);
    }

    #[test]
    fn roundtrip_zero() {
        decode_roundtrip(0);
    }

    #[test]
    fn roundtrip_one_chunk() {
        decode_roundtrip(1);
        decode_roundtrip(CHUNK_LEN);
    }

    #[test]
    fn roundtrip_many_chunks() {
        decode_roundtrip(CHUNK_LEN + 1);
        decode_roundtrip(MAX_PAYLOAD);
    }

    #[test]
    fn rejects_bad_magic() {
        let mut bytes = [0_u8; FRAME_LEN];
        next_frame(Kind::Hello, 1, b"hi", 0, &mut bytes).unwrap();
        bytes[0] = 0;
        assert_eq!(Frame::decode(&bytes).unwrap_err(), Error::BadMagic);
    }

    #[test]
    fn rejects_gap() {
        let mut reassembler = Reassembler::new();
        let mut bytes = [0_u8; FRAME_LEN];
        let payload = [0_u8; CHUNK_LEN + 4];
        next_frame(Kind::Reply, 3, &payload, 0, &mut bytes).unwrap();
        let mut frame = Frame::decode(&bytes).unwrap();
        frame.offset = 4;
        assert_eq!(reassembler.push(&frame).unwrap_err(), Error::OutOfOrder);
    }

    #[test]
    fn rejects_oversized() {
        let mut bytes = [0_u8; FRAME_LEN];
        next_frame(Kind::Reply, 3, b"x", 0, &mut bytes).unwrap();
        let mut frame = Frame::decode(&bytes).unwrap();
        frame.total = (MAX_PAYLOAD + 1) as u32;
        let mut reassembler = Reassembler::new();
        assert_eq!(reassembler.push(&frame).unwrap_err(), Error::BufferFull);
    }

    #[test]
    fn relay_ids_are_unique_and_owner_checked() {
        let mut table = RelayTable::new();
        let first = table.begin(10, 1, 20).unwrap();
        let second = table.begin(11, 1, 21).unwrap();
        assert_ne!(first, second);
        assert_eq!(table.len(), 2);
        // Wrong answering task must not consume the relay.
        assert!(table.take(first, 21).is_none());
        assert_eq!(table.len(), 2);
        let relay = table.take(first, 20).unwrap();
        assert_eq!(relay.caller, 10);
        assert_eq!(relay.caller_txn, 1);
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn relay_table_fills_and_cancels() {
        let mut table = RelayTable::new();
        for index in 0..MAX_RELAYS {
            assert!(table.begin(index as u64, 1, 2).is_some());
        }
        assert!(table.begin(99, 1, 2).is_none());
        table.cancel_caller(3);
        assert_eq!(table.len(), MAX_RELAYS - 1);
        assert!(table.begin(100, 1, 2).is_some());
        table.cancel_caller(100);
        assert_eq!(table.len(), MAX_RELAYS - 1);
    }

    #[test]
    fn inbox_keeps_senders_separate() {
        let mut inbox: Inbox<2> = Inbox::new();
        let a = inbox.slot(7).unwrap() as *mut Reassembler;
        let b = inbox.slot(8).unwrap() as *mut Reassembler;
        assert_ne!(a, b);
        inbox.release(7);
        assert!(inbox.slot(9).is_some());
        // Only two slots: a third live sender is rejected, not corrupted.
        assert!(inbox.slot(10).is_none());
    }

    #[test]
    fn integer_helpers() {
        let mut bytes = [0_u8; 8];
        put_u32(&mut bytes, 0xDEAD_BEEF);
        assert_eq!(get_u32(&bytes), Some(0xDEAD_BEEF));
        put_u64(&mut bytes, 0x1122_3344_5566_7788);
        assert_eq!(get_u64(&bytes), Some(0x1122_3344_5566_7788));
        assert_eq!(get_u32(&bytes[..3]), None);
    }
}
