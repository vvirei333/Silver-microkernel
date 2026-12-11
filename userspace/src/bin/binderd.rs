#![no_std]
#![no_main]

//! EL0 binder broker.
//!
//! Owns the uapi codec, the handle table and the AOSP context manager. It
//! serves two transports:
//!
//! - `Kind::Binder` frames over native IPC (client passes a write buffer,
//!   receives a read buffer);
//! - the kernel's generic port, which `/dev/binder` uses for `BINDER_WRITE_READ`
//!   bytes. The kernel never looks inside them.
//!
//! It also registers `android.echo` on handle 1 so a probe can exercise
//! `getService` plus a transaction without any HAL.

#[path = "../ipc.rs"]
mod ipc;
#[path = "../syscall.rs"]
mod syscall;

use core::panic::PanicInfo;

use android_proto::aosp::{
    write_service_reply, Name, ParcelReader, ParcelWriter, ADD_SERVICE, CHECK_SERVICE,
    CHECK_SERVICE2, GET_SERVICE, GET_SERVICE2,
};
use android_proto::binder_uapi::{
    Command, ReadWriter, TransactionData, WriteCursor, BC_REPLY, BC_TRANSACTION, BR_NOOP,
    BR_REPLY, BR_TRANSACTION, BR_TRANSACTION_COMPLETE, FLAT_TYPE_BINDER, TF_ONE_WAY,
};
use android_proto::broker::{Broker, Handler};
use android_proto::{Kind, Reassembler};

const SERVICE_NAME: &str = "binder.broker";
const ECHO_HANDLE: u32 = 1;
/// The kernel port buffer is larger than the framed transport; broker replies
/// still fit `MAX_PAYLOAD`.
const PORT_BUFFER: usize = 4096;

fn echo(_cookie: u64, _code: u32, input: &[u8], output: &mut [u8]) -> usize {
    let len = input.len().min(output.len());
    output[..len].copy_from_slice(&input[..len]);
    len
}

/// End-to-end context-manager check: a real uapi `BC_TRANSACTION` to handle 0
/// asking for `android.echo`, parsed back as a `BR_REPLY` with a handle.
fn selftest(broker: &mut Broker) -> bool {
    let Some(descriptor) = Name::from_ascii(b"android.os.IServiceManager") else {
        return false;
    };
    let Some(service) = Name::from_ascii(b"android.echo") else {
        return false;
    };
    let mut parcel = [0_u8; 96];
    let mut writer = ParcelWriter::new(&mut parcel);
    if writer.write_string16(&descriptor).is_none() || writer.write_string16(&service).is_none() {
        return false;
    }
    let parcel_len = writer.len();

    let mut write = [0_u8; 192];
    write[0..4].copy_from_slice(&BC_TRANSACTION.to_le_bytes());
    let txn = TransactionData {
        target: 0,
        code: GET_SERVICE,
        data_size: parcel_len as u64,
        ..Default::default()
    };
    write[4..68].copy_from_slice(&txn.encode());
    write[68..68 + parcel_len].copy_from_slice(&parcel[..parcel_len]);

    let mut read = [0_u8; 192];
    let Ok(used) = broker.write_read(&write[..68 + parcel_len], &mut read) else {
        return false;
    };
    if used < 80
        || u32::from_le_bytes(read[0..4].try_into().unwrap()) != BR_TRANSACTION_COMPLETE
        || u32::from_le_bytes(read[4..8].try_into().unwrap()) != BR_REPLY
    {
        return false;
    }
    let Some(reply) = TransactionData::decode(&read[8..72]) else {
        return false;
    };
    let parcel = &read[72..72 + reply.data_size as usize];
    u32::from_le_bytes(parcel[0..4].try_into().unwrap()) == 3
        && u64::from_le_bytes(parcel[8..16].try_into().unwrap()) == u64::from(ECHO_HANDLE)
}


const MAX_LOCAL_NODES: usize = 8;
const LOCAL_NAME_UNITS: usize = 128;
/// First broker handle used for nodes registered by real processes.
const FIRST_LOCAL_HANDLE: u32 = 0x4000_0000;
const MAX_PENDING: usize = 8;
const MAX_AWAIT: usize = 4;
const QCAP: usize = 512;
const QSLOTS: usize = 2;

#[derive(Copy, Clone)]
struct LocalNode {
    used: bool,
    units: [u16; LOCAL_NAME_UNITS],
    len: usize,
    handle: u32,
    owner: u64,
    /// The owner's BBinder pointer (`flat_binder_object.binder`).
    binder: u64,
}

const EMPTY_NODE: LocalNode = LocalNode {
    used: false,
    units: [0; LOCAL_NAME_UNITS],
    len: 0,
    handle: 0,
    owner: 0,
    binder: 0,
};

#[derive(Copy, Clone)]
struct Queued {
    used: bool,
    task: u64,
    len: usize,
    bytes: [u8; QCAP],
}

const EMPTY_QUEUED: Queued = Queued {
    used: false,
    task: 0,
    len: 0,
    bytes: [0; QCAP],
};

#[derive(Copy, Clone)]
struct Awaiting {
    used: bool,
    client: u64,
    owner: u64,
    handle: u32,
}

const EMPTY_AWAIT: Awaiting = Awaiting {
    used: false,
    client: 0,
    owner: 0,
    handle: 0,
};

/// Delivery state for real processes. A context-manager registration turns a
/// local BBinder pointer into a broker handle; a transaction to that handle is
/// forwarded to the owner's parked looper read, and its `BC_REPLY` is routed
/// back to the client that is waiting.
struct Router {
    nodes: [LocalNode; MAX_LOCAL_NODES],
    next_handle: u32,
    /// `(task, seq)` of a looper read parked in the kernel.
    pending: [(u64, u64); MAX_PENDING],
    awaits: [Awaiting; MAX_AWAIT],
    txq: [Queued; QSLOTS],
    repq: [Queued; QSLOTS],
}

impl Router {
    const fn new() -> Self {
        Self {
            nodes: [EMPTY_NODE; MAX_LOCAL_NODES],
            next_handle: FIRST_LOCAL_HANDLE,
            pending: [(0, 0); MAX_PENDING],
            awaits: [EMPTY_AWAIT; MAX_AWAIT],
            txq: [EMPTY_QUEUED; QSLOTS],
            repq: [EMPTY_QUEUED; QSLOTS],
        }
    }

    /// A blocking read arrived. Answer from a queue when something is already
    /// waiting for this task, otherwise park the sequence.
    fn on_empty_read(&mut self, task: u64, seq: u64) -> bool {
        for queue in [&mut self.repq, &mut self.txq] {
            if let Some(index) = queue.iter().position(|q| q.used && q.task == task) {
                let len = queue[index].len;
                queue[index].used = false;
                let ok = {
                    let bytes = &queue[index].bytes[..len];
                    syscall::port_reply(seq, bytes)
                };
                return ok;
            }
        }
        if let Some(slot) = self
            .pending
            .iter_mut()
            .find(|slot| slot.0 == task || slot.0 == 0)
        {
            *slot = (task, seq);
        }
        true
    }

    fn deliver_tx(&mut self, task: u64, bytes: &[u8]) -> bool {
        if let Some(slot) = self.pending.iter_mut().find(|slot| slot.0 == task) {
            let seq = slot.1;
            *slot = (0, 0);
            return syscall::port_reply(seq, bytes);
        }
        queue_put(&mut self.txq, task, bytes)
    }

    fn deliver_reply(&mut self, task: u64, bytes: &[u8]) -> bool {
        if let Some(slot) = self.pending.iter_mut().find(|slot| slot.0 == task) {
            let seq = slot.1;
            *slot = (0, 0);
            return syscall::port_reply(seq, bytes);
        }
        queue_put(&mut self.repq, task, bytes)
    }

    fn serve_local(&mut self, seq: u64, sender: u64, data: &TransactionData, payload: &[u8]) -> bool {
        let code = data.code;
        let Some((name, object)) = parse_local(payload, code == ADD_SERVICE) else {
            return false;
        };
        if code == ADD_SERVICE {
            let Some((kind, binder, _cookie)) = object else {
                return false;
            };
            if kind != FLAT_TYPE_BINDER || binder == 0 {
                return false;
            }
            let Some(slot) = self.nodes.iter_mut().find(|node| !node.used) else {
                return false;
            };
            let units = name.units();
            let len = units.len().min(LOCAL_NAME_UNITS);
            slot.used = true;
            slot.units[..len].copy_from_slice(&units[..len]);
            slot.len = len;
            slot.handle = self.next_handle;
            slot.owner = sender;
            slot.binder = binder;
            self.next_handle = self.next_handle.wrapping_add(1).max(FIRST_LOCAL_HANDLE);
            let status = 0_i32.to_le_bytes();
            return reply_pair(seq, code, &status);
        }
        if matches!(
            code,
            GET_SERVICE | CHECK_SERVICE | GET_SERVICE2 | CHECK_SERVICE2
        ) {
            let units = name.units();
            let Some(node) = self.nodes.iter().find(|node| {
                node.used && node.len == units.len() && node.units[..node.len] == *units
            }) else {
                return false;
            };
            let handle = node.handle;
            let mut payload = [0_u8; 64];
            let Some(len) = write_service_reply(code, Some(handle), &mut payload) else {
                return false;
            };
            return reply_pair(seq, code, &payload[..len]);
        }
        false
    }

    fn on_transaction(
        &mut self,
        seq: u64,
        sender: u64,
        data: &TransactionData,
        payload: &[u8],
        offsets: &[u8],
    ) -> bool {
        let Some(node) = self
            .nodes
            .iter()
            .find(|node| node.used && node.handle == data.target as u32)
        else {
            return false;
        };
        let owner = node.owner;
        let binder = node.binder;
        let mut out = [0_u8; QCAP];
        let Some(len) = build_transaction(data, payload, offsets, binder, &mut out) else {
            return false;
        };
        if !reply_status(seq, BR_TRANSACTION_COMPLETE) {
            return false;
        }
        if data.flags & TF_ONE_WAY == 0 {
            if let Some(slot) = self.awaits.iter_mut().find(|slot| !slot.used) {
                slot.used = true;
                slot.client = sender;
                slot.owner = owner;
                slot.handle = data.target as u32;
            }
        }
        self.deliver_tx(owner, &out[..len]);
        true
    }

    fn on_reply(
        &mut self,
        seq: u64,
        sender: u64,
        data: &TransactionData,
        payload: &[u8],
        offsets: &[u8],
    ) -> bool {
        let Some(index) = self.awaits.iter().position(|slot| slot.used && slot.owner == sender)
        else {
            return false;
        };
        let client = self.awaits[index].client;
        self.awaits[index].used = false;
        let mut out = [0_u8; QCAP];
        let Some(len) = build_reply(data, payload, offsets, &mut out) else {
            return false;
        };
        let _ = reply_status(seq, BR_NOOP);
        self.deliver_reply(client, &out[..len]);
        true
    }

    fn dispatch(&mut self, seq: u64, sender: u64, bytes: &[u8]) -> bool {
        let mut cursor = WriteCursor::new(bytes);
        let Some(command) = cursor.next().ok().flatten() else {
            return false;
        };
        if cursor.next().ok().flatten().is_some() {
            return false;
        }
        let Command::Transaction {
            command,
            data,
            payload,
            offsets,
        } = command
        else {
            return false;
        };
        if command == BC_TRANSACTION {
            if data.target == 0 {
                return self.serve_local(seq, sender, &data, payload);
            }
            return self.on_transaction(seq, sender, &data, payload, offsets);
        }
        if command == BC_REPLY {
            return self.on_reply(seq, sender, &data, payload, offsets);
        }
        false
    }
}

fn queue_put(queue: &mut [Queued; QSLOTS], task: u64, bytes: &[u8]) -> bool {
    let len = bytes.len().min(QCAP);
    let Some(slot) = queue.iter_mut().find(|slot| !slot.used || slot.task == task) else {
        return false;
    };
    slot.used = true;
    slot.task = task;
    slot.len = len;
    slot.bytes[..len].copy_from_slice(&bytes[..len]);
    true
}

fn parse_local(payload: &[u8], want_object: bool) -> Option<(Name, Option<(u32, u64, u64)>)> {
    let offset = if payload.len() >= 12 && &payload[8..12] == b"SYST" {
        12
    } else {
        0
    };
    let mut reader = ParcelReader::new_at(payload, offset);
    let mut descriptor = [0_u16; LOCAL_NAME_UNITS];
    reader.read_string16(&mut descriptor)?;
    let mut units = [0_u16; LOCAL_NAME_UNITS];
    let len = reader.read_string16(&mut units)?;
    let name = Name::from_units(&units[..len])?;
    let object = if want_object {
        Some(reader.read_object_full()?)
    } else {
        None
    };
    Some((name, object))
}

fn reply_pair(seq: u64, code: u32, payload: &[u8]) -> bool {
    let mut out = [0_u8; android_proto::MAX_PAYLOAD];
    let len = {
        let mut writer = ReadWriter::new(&mut out);
        if writer.status(BR_TRANSACTION_COMPLETE).is_err() {
            return false;
        }
        let data = TransactionData {
            code,
            ..Default::default()
        };
        if writer.transaction(BR_REPLY, data, payload, &[]).is_err() {
            return false;
        }
        writer.len()
    };
    syscall::port_reply(seq, &out[..len])
}

fn reply_status(seq: u64, status: u32) -> bool {
    let mut out = [0_u8; 8];
    let len = {
        let mut writer = ReadWriter::new(&mut out);
        if writer.status(status).is_err() {
            return false;
        }
        writer.len()
    };
    syscall::port_reply(seq, &out[..len])
}

fn build_transaction(
    data: &TransactionData,
    payload: &[u8],
    offsets: &[u8],
    cookie: u64,
    out: &mut [u8],
) -> Option<usize> {
    let mut delivered = *data;
    delivered.target = 0;
    delivered.cookie = cookie;
    let mut writer = ReadWriter::new(out);
    writer
        .transaction(BR_TRANSACTION, delivered, payload, offsets)
        .ok()?;
    Some(writer.len())
}

fn build_reply(
    data: &TransactionData,
    payload: &[u8],
    offsets: &[u8],
    out: &mut [u8],
) -> Option<usize> {
    let mut reply = *data;
    reply.target = 0;
    let mut writer = ReadWriter::new(out);
    writer.transaction(BR_REPLY, reply, payload, offsets).ok()?;
    Some(writer.len())
}

#[no_mangle]
#[link_section = ".text._start"]
pub extern "C" fn _start(_silverd_id: u64) -> ! {
    for _ in 0..100 {
        if syscall::register(SERVICE_NAME) {
            break;
        }
        syscall::sleep(200);
    }
    syscall::klog(b"BINDERD: ready\r\n");

    let mut broker = Broker::new();
    let _ = broker.register(ECHO_HANDLE, 0, echo as Handler);
    if let Some(name) = Name::from_ascii(b"android.echo") {
        let _ = broker.add_service(name, ECHO_HANDLE);
    }
    if selftest(&mut broker) {
        syscall::klog(b"BINDERD: SELFTEST PASS\r\n");
    } else {
        syscall::klog(b"BINDERD: SELFTEST FAIL\r\n");
    }

    // Attaching the port makes `/dev/binder` forward uapi buffers here.
    let port_attached = syscall::port_attach();
    if port_attached {
        syscall::klog(b"BINDERD: port attached\r\n");
    }

    let mut reassembler = Reassembler::new();
    let mut port_request = [0_u8; PORT_BUFFER];
    // A looper thread with nothing to write blocks in the ioctl waiting for
    // commands. Park its sequence instead of answering NOOP (which would make
    // libbinder spin); a later transaction completes it. The kernel abandons a
    // parked sequence after its wait timeout, and the entry is replaced on the
    // next fetch from the same task.
    let mut router = Router::new();
    loop {
        if port_attached {
            let mut sender = 0_u64;
            if let Some((seq, length)) = syscall::port_fetch_id(&mut port_request, &mut sender) {
                if length == 0 {
                    let _ = router.on_empty_read(sender, seq);
                    continue;
                }
                if router.dispatch(seq, sender, &port_request[..length]) {
                    continue;
                }
                let mut read = [0_u8; android_proto::MAX_PAYLOAD];
                let reply = match broker.write_read(&port_request[..length], &mut read) {
                    Ok(len) => &read[..len],
                    Err(_) => &[][..],
                };
                let _ = syscall::port_reply(seq, reply);
                continue;
            }
        }

        let mut message = ipc::Message::new(0, &[]);
        if syscall::receive_timeout(&mut message, 0).is_err() {
            syscall::sleep(5);
            continue;
        }
        let Ok(frame) = android_proto::Frame::decode(&message.payload) else {
            continue;
        };
        let Ok(Some((kind, txn))) = reassembler.push(&frame) else {
            continue;
        };
        if kind != Kind::Binder {
            continue;
        }
        let mut read = [0_u8; android_proto::MAX_PAYLOAD];
        let reply = match broker.write_read(reassembler.payload(), &mut read) {
            Ok(len) => &read[..len],
            Err(_) => &[][..],
        };
        let mut chunk = [0_u8; android_proto::FRAME_LEN];
        let mut offset = 0;
        loop {
            let Ok(next) =
                android_proto::next_frame(Kind::Binder, txn, reply, offset, &mut chunk)
            else {
                break;
            };
            let _ = syscall::send(message.sender, &ipc::Message::new(0, &chunk));
            if next >= reply.len() {
                break;
            }
            offset = next;
        }
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {
        unsafe { core::arch::asm!("wfe", options(nomem, nostack)) };
    }
}
