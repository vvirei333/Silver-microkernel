//! Linux-binder uapi types for the Phase 6 shim.
//!
//! These are the ABI structures an unmodified `libbinder` exchanges with a
//! binder device through `BINDER_WRITE_READ`. The Silver kernel does not parse
//! them: an EL0 shim service does, and it forwards transactions over the native
//! framed transport. Keeping the exact 64-bit little-endian layout here lets
//! host tests pin the ABI before that service exists.
//!
//! Source: `include/uapi/linux/android/binder.h`. Sizes are the 64-bit ones
//! used by arm64 Android.

#![allow(dead_code)]

// ---------------------------------------------------------------------------
// ioctls (`_IOC` encoding is shared by every architecture)
// ---------------------------------------------------------------------------

pub const IOC_WRITE: u32 = 1;
pub const IOC_READ: u32 = 2;

const fn ioc(direction: u32, ty: u32, nr: u32, size: u32) -> u32 {
    (direction << 30) | (size << 16) | (ty << 8) | nr
}

pub const BINDER_WRITE_READ: u32 = ioc(
    IOC_WRITE | IOC_READ,
    b'b' as u32,
    1,
    WriteRead::LEN as u32,
);
pub const BINDER_SET_MAX_THREADS: u32 = ioc(IOC_WRITE, b'b' as u32, 5, 4);
pub const BINDER_SET_CONTEXT_MGR: u32 = ioc(IOC_WRITE, b'b' as u32, 7, 4);
pub const BINDER_THREAD_EXIT: u32 = ioc(IOC_WRITE, b'b' as u32, 8, 4);
pub const BINDER_VERSION: u32 = ioc(IOC_WRITE | IOC_READ, b'b' as u32, 9, 4);

/// `BINDER_CURRENT_PROTOCOL_VERSION` in Android 16.
pub const PROTOCOL_VERSION: i32 = 8;

// ---------------------------------------------------------------------------
// Commands written by libbinder (`BC_*`)
// ---------------------------------------------------------------------------

pub const BC_TRANSACTION: u32 = ioc(IOC_WRITE, b'c' as u32, 0, TransactionData::LEN as u32);
pub const BC_REPLY: u32 = ioc(IOC_WRITE, b'c' as u32, 1, TransactionData::LEN as u32);
pub const BC_ACQUIRE: u32 = ioc(IOC_WRITE, b'c' as u32, 2, 4);
pub const BC_RELEASE: u32 = ioc(IOC_WRITE, b'c' as u32, 3, 4);
pub const BC_DECREFS: u32 = ioc(IOC_WRITE, b'c' as u32, 4, 4);
pub const BC_INCREFS: u32 = ioc(IOC_WRITE, b'c' as u32, 5, 4);
pub const BC_ACQUIRE_DONE: u32 = ioc(IOC_WRITE, b'c' as u32, 6, 8);
pub const BC_RELEASE_DONE: u32 = ioc(IOC_WRITE, b'c' as u32, 7, 8);
pub const BC_INCREFS_DONE: u32 = ioc(IOC_WRITE, b'c' as u32, 8, 8);
pub const BC_ENTER_LOOPER: u32 = ioc(0, b'c' as u32, 0x0c, 0);
pub const BC_EXIT_LOOPER: u32 = ioc(0, b'c' as u32, 0x0d, 0);
pub const BC_REQUEST_DEATH_NOTIFICATION: u32 = ioc(IOC_WRITE, b'c' as u32, 0x0e, 16);
pub const BC_CLEAR_DEATH_NOTIFICATION: u32 = ioc(IOC_WRITE, b'c' as u32, 0x0f, 16);
pub const BC_DEAD_BINDER_DONE: u32 = ioc(IOC_WRITE, b'c' as u32, 0x10, 8);
pub const BC_FREE_BUFFER: u32 = ioc(IOC_WRITE, b'c' as u32, 0x11, 8);
pub const BC_ATTEMPT_ACQUIRE: u32 = ioc(IOC_WRITE, b'c' as u32, 0x12, 8);

// ---------------------------------------------------------------------------
// Commands returned by the driver (`BR_*`)
// ---------------------------------------------------------------------------

pub const BR_OK: u32 = ioc(0, b'r' as u32, 1, 0);
pub const BR_TRANSACTION: u32 = ioc(IOC_READ, b'r' as u32, 2, TransactionData::LEN as u32);
pub const BR_REPLY: u32 = ioc(IOC_READ, b'r' as u32, 3, TransactionData::LEN as u32);
pub const BR_ACQUIRE_RESULT: u32 = ioc(IOC_READ, b'r' as u32, 4, 4);
pub const BR_DEAD_REPLY: u32 = ioc(0, b'r' as u32, 5, 0);
pub const BR_TRANSACTION_COMPLETE: u32 = ioc(0, b'r' as u32, 6, 0);
pub const BR_INCREFS: u32 = ioc(IOC_READ, b'r' as u32, 7, 16);
pub const BR_ACQUIRE: u32 = ioc(IOC_READ, b'r' as u32, 8, 16);
pub const BR_RELEASE: u32 = ioc(IOC_READ, b'r' as u32, 9, 16);
pub const BR_DECREFS: u32 = ioc(IOC_READ, b'r' as u32, 0x0a, 16);
pub const BR_ATTEMPT_ACQUIRE: u32 = ioc(IOC_READ, b'r' as u32, 0x0b, 8);
pub const BR_NOOP: u32 = ioc(0, b'r' as u32, 0x0c, 0);
pub const BR_SPAWN_LOOPER: u32 = ioc(0, b'r' as u32, 0x0d, 0);
pub const BR_FINISHED: u32 = ioc(0, b'r' as u32, 0x0e, 0);
pub const BR_DEAD_BINDER: u32 = ioc(IOC_READ, b'r' as u32, 0x0f, 8);
pub const BR_CLEAR_DEATH_NOTIFICATION_DONE: u32 = ioc(IOC_READ, b'r' as u32, 0x10, 8);
pub const BR_FAILED_REPLY: u32 = ioc(0, b'r' as u32, 0x11, 0);

// ---------------------------------------------------------------------------
// struct binder_write_read
// ---------------------------------------------------------------------------

/// The argument to `BINDER_WRITE_READ`. Six 64-bit fields, 48 bytes.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct WriteRead {
    pub write_size: u64,
    pub write_consumed: u64,
    pub write_buffer: u64,
    pub read_size: u64,
    pub read_consumed: u64,
    pub read_buffer: u64,
}

impl WriteRead {
    pub const LEN: usize = 48;

    pub fn encode(self) -> [u8; Self::LEN] {
        let mut out = [0_u8; Self::LEN];
        for (index, value) in [
            self.write_size,
            self.write_consumed,
            self.write_buffer,
            self.read_size,
            self.read_consumed,
            self.read_buffer,
        ]
        .into_iter()
        .enumerate()
        {
            out[index * 8..index * 8 + 8].copy_from_slice(&value.to_le_bytes());
        }
        out
    }

    pub fn decode(input: &[u8]) -> Option<Self> {
        if input.len() < Self::LEN {
            return None;
        }
        let mut field = [0_u64; 6];
        for (index, slot) in field.iter_mut().enumerate() {
            let at = index * 8;
            *slot = u64::from_le_bytes(input[at..at + 8].try_into().ok()?);
        }
        Some(Self {
            write_size: field[0],
            write_consumed: field[1],
            write_buffer: field[2],
            read_size: field[3],
            read_consumed: field[4],
            read_buffer: field[5],
        })
    }
}

// ---------------------------------------------------------------------------
// struct binder_transaction_data
// ---------------------------------------------------------------------------

/// Target of a `BC_TRANSACTION`: a handle for a remote binder, or a pointer
/// for a local node. The two share one 64-bit word; `handle` is the low half.
pub const TF_ONE_WAY: u32 = 0x01;
pub const TF_ROOT_OBJECT: u32 = 0x04;
pub const TF_STATUS_CODE: u32 = 0x08;
pub const TF_ACCEPT_FDS: u32 = 0x10;
pub const TF_CLEAR_BUF: u32 = 0x20;

/// 64-bit layout of `binder_transaction_data`, 64 bytes:
///
/// ```text
///  0 target (u64: handle in the low word, or local ptr)
///  8 cookie          u64
/// 16 code            u32
/// 20 flags           u32
/// 24 sender_pid      i32
/// 28 sender_euid     u32
/// 32 data_size       u64
/// 40 offsets_size    u64
/// 48 data.buffer     u64
/// 56 data.offsets    u64
/// ```
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TransactionData {
    pub target: u64,
    pub cookie: u64,
    pub code: u32,
    pub flags: u32,
    pub sender_pid: i32,
    pub sender_euid: u32,
    pub data_size: u64,
    pub offsets_size: u64,
    pub data_buffer: u64,
    pub data_offsets: u64,
}

impl TransactionData {
    pub const LEN: usize = 64;

    /// True when the target names a remote handle instead of a local node.
    pub fn is_handle(&self) -> bool {
        self.target & 0xffff_ffff_0000_0000 == 0
    }

    pub fn handle(&self) -> u32 {
        self.target as u32
    }

    pub fn oneway(&self) -> bool {
        self.flags & TF_ONE_WAY != 0
    }

    pub fn encode(self) -> [u8; Self::LEN] {
        let mut out = [0_u8; Self::LEN];
        out[0..8].copy_from_slice(&self.target.to_le_bytes());
        out[8..16].copy_from_slice(&self.cookie.to_le_bytes());
        out[16..20].copy_from_slice(&self.code.to_le_bytes());
        out[20..24].copy_from_slice(&self.flags.to_le_bytes());
        out[24..28].copy_from_slice(&self.sender_pid.to_le_bytes());
        out[28..32].copy_from_slice(&self.sender_euid.to_le_bytes());
        out[32..40].copy_from_slice(&self.data_size.to_le_bytes());
        out[40..48].copy_from_slice(&self.offsets_size.to_le_bytes());
        out[48..56].copy_from_slice(&self.data_buffer.to_le_bytes());
        out[56..64].copy_from_slice(&self.data_offsets.to_le_bytes());
        out
    }

    pub fn decode(input: &[u8]) -> Option<Self> {
        if input.len() < Self::LEN {
            return None;
        }
        let u32_at = |at: usize| u32::from_le_bytes(input[at..at + 4].try_into().unwrap());
        let u64_at = |at: usize| u64::from_le_bytes(input[at..at + 8].try_into().unwrap());
        Some(Self {
            target: u64_at(0),
            cookie: u64_at(8),
            code: u32_at(16),
            flags: u32_at(20),
            sender_pid: u32_at(24) as i32,
            sender_euid: u32_at(28),
            data_size: u64_at(32),
            offsets_size: u64_at(40),
            data_buffer: u64_at(48),
            data_offsets: u64_at(56),
        })
    }
}

/// `struct binder_version { __s32 protocol_version; }`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Version {
    pub protocol: i32,
}

impl Version {
    pub const LEN: usize = 4;

    pub fn encode(self) -> [u8; Self::LEN] {
        self.protocol.to_le_bytes()
    }

    pub fn decode(input: &[u8]) -> Option<Self> {
        if input.len() < Self::LEN {
            return None;
        }
        Some(Self {
            protocol: i32::from_le_bytes(input[..4].try_into().unwrap()),
        })
    }
}

// ---------------------------------------------------------------------------
// flat_binder_object
// ---------------------------------------------------------------------------

// `B_PACK_CHARS(c1, c2, c3, B_TYPE_LARGE)` from <linux/android/binder.h>.
// These are four-character tags, not small enums: libbinder validates them.
pub const FLAT_TYPE_BINDER: u32 = 0x7362_2a85; // 's','b','*',0x85
pub const FLAT_TYPE_WEAK_BINDER: u32 = 0x7762_2a85; // 'w','b','*',0x85
pub const FLAT_TYPE_HANDLE: u32 = 0x7368_2a85; // 's','h','*',0x85
pub const FLAT_TYPE_WEAK_HANDLE: u32 = 0x7768_2a85; // 'w','h','*',0x85
pub const FLAT_TYPE_FD: u32 = 0x6664_2a85; // 'f','d','*',0x85
pub const FLAT_TYPE_CLEAR_BUF: u32 = 5;

/// `struct flat_binder_object`, 24 bytes on arm64. The two unions share their
/// words, so the raw form keeps the full 8-byte slots and interprets them by
/// `kind`:
///
/// - binder/weak: `pointer` is the node pointer, `cookie` the node cookie.
/// - handle: `pointer`'s low word is the handle, `cookie` is unused.
/// - fd: `cookie`'s low word is the descriptor.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FlatObject {
    pub kind: u32,
    pub flags: u32,
    pub pointer: u64,
    pub cookie: u64,
}

impl FlatObject {
    pub const LEN: usize = 24;

    pub fn encode(self) -> [u8; Self::LEN] {
        let mut out = [0_u8; Self::LEN];
        out[0..4].copy_from_slice(&self.kind.to_le_bytes());
        out[4..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..16].copy_from_slice(&self.pointer.to_le_bytes());
        out[16..24].copy_from_slice(&self.cookie.to_le_bytes());
        out
    }

    pub fn decode(input: &[u8]) -> Option<Self> {
        if input.len() < Self::LEN {
            return None;
        }
        Some(Self {
            kind: u32::from_le_bytes(input[0..4].try_into().unwrap()),
            flags: u32::from_le_bytes(input[4..8].try_into().unwrap()),
            pointer: u64::from_le_bytes(input[8..16].try_into().unwrap()),
            cookie: u64::from_le_bytes(input[16..24].try_into().unwrap()),
        })
    }

    pub fn handle(&self) -> Option<u32> {
        (self.kind == FLAT_TYPE_HANDLE).then_some(self.pointer as u32)
    }

    pub fn fd(&self) -> Option<u32> {
        (self.kind == FLAT_TYPE_FD).then_some(self.cookie as u32)
    }
}

// ---------------------------------------------------------------------------
// Parsing a `BINDER_WRITE_READ` write buffer
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ParseError {
    /// The buffer ends in the middle of a command or its payload.
    ShortBuffer,
    /// The command word's size field or command value is not a binder command.
    BadCommand(u32),
    /// `data_size + offsets_size` overflows or exceeds the remaining buffer.
    BadTransaction,
}

/// One command from the write buffer. `payload` is the command's fixed-size
/// argument (empty for `BC_ENTER_LOOPER`); for transactions it is split into
/// the parcel and the offsets array so the shim never re-parses the raw bytes.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Command<'a> {
    Transaction {
        command: u32,
        data: TransactionData,
        payload: &'a [u8],
        offsets: &'a [u8],
    },
    /// A fixed-size command other than a transaction (`BC_ACQUIRE`,
    /// `BC_REQUEST_DEATH_NOTIFICATION`, `BC_ENTER_LOOPER`, ...).
    Fixed { command: u32, payload: &'a [u8] },
}

/// Walks the write buffer of a `BINDER_WRITE_READ`. The buffer is a sequence of
/// `[u32 command][command argument]`, where the argument length is encoded in
/// the command word's `_IOC_SIZE` bits. Every step is bounds-checked; a shim
/// must reject the whole ioctl on the first error.
pub struct WriteCursor<'a> {
    buffer: &'a [u8],
    offset: usize,
}

impl<'a> WriteCursor<'a> {
    pub fn new(buffer: &'a [u8]) -> Self {
        Self { buffer, offset: 0 }
    }

    pub fn consumed(&self) -> usize {
        self.offset
    }

    pub fn next(&mut self) -> Result<Option<Command<'a>>, ParseError> {
        if self.offset == self.buffer.len() {
            return Ok(None);
        }
        if self.buffer.len() - self.offset < 4 {
            return Err(ParseError::ShortBuffer);
        }
        let command = u32::from_le_bytes(
            self.buffer[self.offset..self.offset + 4]
                .try_into()
                .unwrap(),
        );
        let mut cursor = self.offset + 4;
        let mut take = |len: usize| -> Result<&'a [u8], ParseError> {
            let end = cursor.checked_add(len).ok_or(ParseError::ShortBuffer)?;
            if end > self.buffer.len() {
                return Err(ParseError::ShortBuffer);
            }
            let slice = &self.buffer[cursor..end];
            cursor = end;
            Ok(slice)
        };

        let command = match command {
            BC_TRANSACTION | BC_REPLY => {
                let argument = take(TransactionData::LEN)?;
                let data = TransactionData::decode(argument).ok_or(ParseError::BadTransaction)?;
                let parcel = take(data.data_size as usize).map_err(|_| ParseError::BadTransaction)?;
                let offsets =
                    take(data.offsets_size as usize).map_err(|_| ParseError::BadTransaction)?;
                self.offset = cursor;
                return Ok(Some(Command::Transaction {
                    command,
                    data,
                    payload: parcel,
                    offsets,
                }));
            }
            BINDER_VERSION => {
                // Only meaningful on the read side; refuse it as a write.
                return Err(ParseError::BadCommand(command));
            }
            other => other,
        };

        let size = ((command >> 16) & 0x3fff) as usize;
        if size == 0 {
            if matches!(
                command,
                BC_ENTER_LOOPER | BC_EXIT_LOOPER
            ) {
                self.offset = cursor;
                return Ok(Some(Command::Fixed {
                    command,
                    payload: &[],
                }));
            }
            return Err(ParseError::BadCommand(command));
        }
        let payload = take(size)?;
        self.offset = cursor;
        Ok(Some(Command::Fixed { command, payload }))
    }
}

// ---------------------------------------------------------------------------
// Building the read buffer
// ---------------------------------------------------------------------------

/// Appends driver replies to the read half of `BINDER_WRITE_READ`. The caller
/// owns the destination slice; this type never allocates and fails closed when
/// the buffer is too small.
pub struct ReadWriter<'a> {
    out: &'a mut [u8],
    offset: usize,
}

impl<'a> ReadWriter<'a> {
    pub fn new(out: &'a mut [u8]) -> Self {
        Self { out, offset: 0 }
    }

    pub fn len(&self) -> usize {
        self.offset
    }

    pub fn is_empty(&self) -> bool {
        self.offset == 0
    }

    fn append(&mut self, bytes: &[u8]) -> Result<usize, ParseError> {
        let end = self.offset.checked_add(bytes.len()).ok_or(ParseError::ShortBuffer)?;
        if end > self.out.len() {
            return Err(ParseError::ShortBuffer);
        }
        self.out[self.offset..end].copy_from_slice(bytes);
        self.offset = end;
        Ok(bytes.len())
    }

    /// A zero-length status command: `BR_NOOP`, `BR_TRANSACTION_COMPLETE`,
    /// `BR_DEAD_REPLY`, `BR_FAILED_REPLY`, `BR_FINISHED`, `BR_SPAWN_LOOPER`.
    pub fn status(&mut self, command: u32) -> Result<usize, ParseError> {
        if !matches!(
            command,
            BR_NOOP
                | BR_TRANSACTION_COMPLETE
                | BR_DEAD_REPLY
                | BR_FAILED_REPLY
                | BR_FINISHED
                | BR_SPAWN_LOOPER
        ) {
            return Err(ParseError::BadCommand(command));
        }
        self.append(&command.to_le_bytes())
    }

    /// A fixed-argument driver command (`BR_DEAD_BINDER`,
    /// `BR_CLEAR_DEATH_NOTIFICATION_DONE`, ...). The argument must match the
    /// command's `_IOC_SIZE`.
    pub fn fixed(&mut self, command: u32, argument: &[u8]) -> Result<usize, ParseError> {
        let size = ((command >> 16) & 0x3fff) as usize;
        if size != argument.len() || command == BR_TRANSACTION || command == BR_REPLY {
            return Err(ParseError::BadCommand(command));
        }
        let mut total = self.append(&command.to_le_bytes())?;
        total += self.append(argument)?;
        Ok(total)
    }

    /// A `BR_TRANSACTION` or `BR_REPLY` followed by its parcel and offsets.
    /// `data_size`/`offsets_size` are filled from the slices; the pointer
    /// fields stay as the caller set them (they name the receiver's buffer).
    pub fn transaction(
        &mut self,
        command: u32,
        mut data: TransactionData,
        payload: &[u8],
        offsets: &[u8],
    ) -> Result<usize, ParseError> {
        if command != BR_TRANSACTION && command != BR_REPLY {
            return Err(ParseError::BadCommand(command));
        }
        data.data_size = payload.len() as u64;
        data.offsets_size = offsets.len() as u64;
        let mut total = self.append(&command.to_le_bytes())?;
        total += self.append(&data.encode())?;
        total += self.append(payload)?;
        total += self.append(offsets)?;
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uapi_constants_match_android_header() {
        // Values from android/binder.h on arm64.
        assert_eq!(BINDER_WRITE_READ, 0xc030_6201);
        assert_eq!(BINDER_VERSION, 0xc004_6209);
        assert_eq!(BINDER_SET_MAX_THREADS, 0x4004_6205);
        assert_eq!(BINDER_SET_CONTEXT_MGR, 0x4004_6207);
        assert_eq!(BC_TRANSACTION, 0x4040_6300);
        assert_eq!(BC_REPLY, 0x4040_6301);
        assert_eq!(BC_ENTER_LOOPER, 0x0000_630c);
        assert_eq!(BC_FREE_BUFFER, 0x4008_6311);
        assert_eq!(BR_TRANSACTION, 0x8040_7202);
        assert_eq!(BR_REPLY, 0x8040_7203);
        assert_eq!(BR_DEAD_REPLY, 0x0000_7205);
        assert_eq!(BR_TRANSACTION_COMPLETE, 0x0000_7206);
        assert_eq!(BR_FAILED_REPLY, 0x0000_7211);
    }

    #[test]
    fn struct_sizes_match_the_uapi() {
        assert_eq!(WriteRead::LEN, 48);
        assert_eq!(TransactionData::LEN, 64);
        assert_eq!(FlatObject::LEN, 24);
    }

    #[test]
    fn write_read_roundtrip() {
        let request = WriteRead {
            write_size: 0x40,
            write_consumed: 0,
            write_buffer: 0x1000,
            read_size: 0x100,
            read_consumed: 0,
            read_buffer: 0x2000,
        };
        assert_eq!(WriteRead::decode(&request.encode()), Some(request));
    }

    #[test]
    fn transaction_data_layout() {
        let txn = TransactionData {
            target: 0x1234,
            code: 7,
            flags: TF_ONE_WAY,
            sender_pid: 42,
            sender_euid: 1000,
            data_size: 16,
            offsets_size: 8,
            data_buffer: 0xdead_beef,
            data_offsets: 0xfeed_face,
            ..Default::default()
        };
        let bytes = txn.encode();
        // target lives at 0..8, data_size at 32..40 (padding at 28..32).
        assert_eq!(&bytes[0..8], &0x1234_u64.to_le_bytes());
        assert_eq!(&bytes[32..40], &16_u64.to_le_bytes());
        assert_eq!(TransactionData::decode(&bytes), Some(txn));
        assert!(txn.is_handle());
        assert_eq!(txn.handle(), 0x1234);
        assert!(txn.oneway());
    }

    #[test]
    fn local_pointer_target_is_not_a_handle() {
        let txn = TransactionData {
            target: 0xffff_0000_0000_1000,
            ..Default::default()
        };
        assert!(!txn.is_handle());
    }

    #[test]
    fn flat_object_interpretation() {
        let handle = FlatObject {
            kind: FLAT_TYPE_HANDLE,
            pointer: 0x55,
            ..Default::default()
        };
        assert_eq!(handle.handle(), Some(0x55));
        assert_eq!(handle.fd(), None);

        let fd = FlatObject {
            kind: FLAT_TYPE_FD,
            cookie: 9,
            ..Default::default()
        };
        assert_eq!(fd.fd(), Some(9));
        assert_eq!(FlatObject::decode(&fd.encode()), Some(fd));
    }

    #[test]
    fn short_buffers_are_refused() {
        assert_eq!(WriteRead::decode(&[0; 47]), None);
        assert_eq!(TransactionData::decode(&[0; 63]), None);
        assert_eq!(FlatObject::decode(&[0; 23]), None);
        assert_eq!(Version::decode(&[0; 3]), None);
    }

    #[test]
    fn parses_a_transaction_and_its_parcel() {
        let mut buffer = [0_u8; 4 + 64 + 5 + 8];
        let command = BC_TRANSACTION.to_le_bytes();
        buffer[0..4].copy_from_slice(&command);
        let txn = TransactionData {
            target: 0x42,
            code: 3,
            data_size: 5,
            offsets_size: 8,
            ..Default::default()
        };
        buffer[4..68].copy_from_slice(&txn.encode());
        buffer[68..73].copy_from_slice(b"hello");
        buffer[73..81].copy_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
        let mut cursor = WriteCursor::new(&buffer);
        let parsed = cursor.next().unwrap().unwrap();
        match parsed {
            Command::Transaction {
                command,
                data,
                payload,
                offsets,
            } => {
                assert_eq!(command, BC_TRANSACTION);
                assert_eq!(data.handle(), 0x42);
                assert_eq!(payload, b"hello");
                assert_eq!(offsets.len(), 8);
            }
            _ => panic!("expected a transaction"),
        }
        assert!(cursor.next().unwrap().is_none());
        assert_eq!(cursor.consumed(), buffer.len());
    }

    #[test]
    fn parses_back_to_back_fixed_commands() {
        let mut buffer = [0_u8; 4 + 4 + 4];
        buffer[0..4].copy_from_slice(&BC_ACQUIRE.to_le_bytes());
        buffer[4..8].copy_from_slice(&7_u32.to_le_bytes());
        buffer[8..12].copy_from_slice(&BC_ENTER_LOOPER.to_le_bytes());
        let mut cursor = WriteCursor::new(&buffer);
        assert_eq!(
            cursor.next().unwrap(),
            Some(Command::Fixed {
                command: BC_ACQUIRE,
                payload: &7_u32.to_le_bytes()
            })
        );
        assert_eq!(
            cursor.next().unwrap(),
            Some(Command::Fixed {
                command: BC_ENTER_LOOPER,
                payload: &[]
            })
        );
        assert!(cursor.next().unwrap().is_none());
    }

    #[test]
    fn truncated_or_unknown_commands_fail() {
        assert_eq!(
            WriteCursor::new(&BC_TRANSACTION.to_le_bytes()).next(),
            Err(ParseError::ShortBuffer)
        );
        let mut bad = [0_u8; 4];
        bad.copy_from_slice(&0x1234_u32.to_le_bytes());
        assert!(matches!(
            WriteCursor::new(&bad).next(),
            Err(ParseError::BadCommand(_))
        ));
    }

    #[test]
    fn oversized_transaction_is_refused() {
        let mut buffer = [0_u8; 4 + 64];
        buffer[0..4].copy_from_slice(&BC_REPLY.to_le_bytes());
        let txn = TransactionData {
            data_size: u64::MAX,
            ..Default::default()
        };
        buffer[4..68].copy_from_slice(&txn.encode());
        assert!(matches!(
            WriteCursor::new(&buffer).next(),
            Err(ParseError::BadTransaction) | Err(ParseError::ShortBuffer)
        ));
    }

    #[test]
    fn read_writer_emits_status_and_transaction() {
        let mut out = [0_u8; 4 + 4 + 4 + 64 + 4 + 8];
        let mut writer = ReadWriter::new(&mut out);
        writer.status(BR_NOOP).unwrap();
        writer.status(BR_TRANSACTION_COMPLETE).unwrap();
        let txn = TransactionData {
            target: 0x77,
            code: 2,
            ..Default::default()
        };
        writer
            .transaction(BR_TRANSACTION, txn, b"data", &[0; 8])
            .unwrap();
        let used = writer.len();
        assert_eq!(
            u32::from_le_bytes(out[0..4].try_into().unwrap()),
            BR_NOOP
        );
        assert_eq!(
            u32::from_le_bytes(out[4..8].try_into().unwrap()),
            BR_TRANSACTION_COMPLETE
        );
        assert_eq!(
            u32::from_le_bytes(out[8..12].try_into().unwrap()),
            BR_TRANSACTION
        );
        let decoded = TransactionData::decode(&out[12..76]).unwrap();
        assert_eq!(decoded.data_size, 4);
        assert_eq!(decoded.offsets_size, 8);
        assert_eq!(&out[76..80], b"data");
        assert_eq!(used, out.len());
    }

    #[test]
    fn read_writer_refuses_wrong_command_and_small_buffer() {
        let mut out = [0_u8; 8];
        let mut writer = ReadWriter::new(&mut out);
        assert!(matches!(
            writer.status(BC_TRANSACTION),
            Err(ParseError::BadCommand(_))
        ));
        let mut tiny = [0_u8; 3];
        let mut writer = ReadWriter::new(&mut tiny);
        assert_eq!(writer.status(BR_NOOP), Err(ParseError::ShortBuffer));
    }

    #[test]
    fn write_buffer_to_reply_roundtrip() {
        // A client BC_TRANSACTION, as libbinder would put it in the write half.
        let mut write = [0_u8; 4 + 64 + 2];
        write[0..4].copy_from_slice(&BC_TRANSACTION.to_le_bytes());
        let request = TransactionData {
            target: 5,
            code: 9,
            data_size: 2,
            ..Default::default()
        };
        write[4..68].copy_from_slice(&request.encode());
        write[68..70].copy_from_slice(b"hi");

        let mut cursor = WriteCursor::new(&write);
        let Some(Command::Transaction { data, payload, .. }) = cursor.next().unwrap() else {
            panic!("expected a transaction");
        };
        assert_eq!(data.handle(), 5);
        assert_eq!(payload, b"hi");

        // The shim answers with BR_REPLY carrying the same code and handle.
        let mut read = [0_u8; 4 + 64 + 2];
        let mut writer = ReadWriter::new(&mut read);
        let reply = TransactionData {
            target: data.target,
            code: data.code,
            ..Default::default()
        };
        writer.transaction(BR_REPLY, reply, b"ok", &[]).unwrap();

        assert_eq!(
            u32::from_le_bytes(read[0..4].try_into().unwrap()),
            BR_REPLY
        );
        let decoded = TransactionData::decode(&read[4..68]).unwrap();
        assert_eq!(decoded.handle(), 5);
        assert_eq!(decoded.code, 9);
        assert_eq!(&read[68..70], b"ok");
    }
}
