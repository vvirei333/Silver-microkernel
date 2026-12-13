//! A tiny request/reply port between the kernel and one EL0 device server.
//!
//! It exists so a Linux-ABI device node can hand opaque bytes to a userspace
//! service without the kernel growing device semantics. The kernel keeps a
//! small queue of in-flight buffers keyed by a sequence number; binder is only
//! the first user and the buffers stay opaque.
//!
//! Protocol:
//! 1. the server calls [`attach`] (one server at a time);
//! 2. a client submits a write buffer with [`submit`] and blocks in
//!    [`wait_done`] while the server is alive;
//! 3. the server copies one pending request with [`take_write`], processes it
//!    and calls [`complete`] with the reply bytes for that sequence;
//! 4. the client copies its reply with [`take_read`], which frees the slot.
//!
//! The queue matters: Android services issue binder ioctls from several
//! threads, and a single in-flight slot returned `EAGAIN` to every second
//! caller. The server may also take a request and answer it later (a looper
//! read waits for a transaction), so `take_write` marks a slot as taken and
//! never hands it out twice.

use crate::mutex::Mutex;

pub const MAX_BUFFER: usize = 4096;
/// In-flight requests. Enough for the binder looper threads plus a burst of
/// clients; a full queue fails the ioctl instead of overwriting a live buffer.
const SLOTS: usize = 64;
/// Generous upper bound so a wedged server cannot hang an ioctl forever.
const WAIT_TICKS: u32 = 2000;

const FREE: u8 = 0;
const REQUEST: u8 = 1;
const TAKEN: u8 = 2;
const DONE: u8 = 3;

#[derive(Copy, Clone)]
struct Slot {
    seq: u64,
    /// Task that submitted the request. Binder delivery keys a looper read by
    /// this id.
    sender: u64,
    state: u8,
    write_len: usize,
    read_len: usize,
    write: [u8; MAX_BUFFER],
    read: [u8; MAX_BUFFER],
}

const EMPTY_SLOT: Slot = Slot {
    seq: 0,
    sender: 0,
    state: FREE,
    write_len: 0,
    read_len: 0,
    write: [0; MAX_BUFFER],
    read: [0; MAX_BUFFER],
};

struct Port {
    server: u64,
    next_seq: u64,
    slots: [Slot; SLOTS],
}

const EMPTY: Port = Port {
    server: 0,
    next_seq: 0,
    slots: [EMPTY_SLOT; SLOTS],
};

static PORT: Mutex<Port> = Mutex::new(EMPTY);

/// Registers the calling task as the single device server. A live server wins;
/// a dead one is replaced so a restart can recover.
pub fn attach() -> bool {
    let task = crate::scheduler::current_task_id();
    let mut port = PORT.lock();
    if port.server != 0 && crate::scheduler::task_alive(port.server) {
        return port.server == task;
    }
    port.server = task;
    port.next_seq = 0;
    for slot in &mut port.slots {
        *slot = EMPTY_SLOT;
    }
    true
}

/// Task id of the attached device server (0 when none is attached). The
/// binder shim needs it to translate descriptors carried by a reply.
pub fn server_task() -> u64 {
    PORT.lock().server
}

pub fn server_alive() -> bool {
    let port = PORT.lock();
    port.server != 0 && crate::scheduler::task_alive(port.server)
}

/// Queues one request. Fails when every slot is busy or no server is attached.
pub fn submit(sender: u64, bytes: &[u8]) -> Option<u64> {
    if bytes.len() > MAX_BUFFER {
        return None;
    }
    let mut port = PORT.lock();
    if port.server == 0 || !crate::scheduler::task_alive(port.server) {
        return None;
    }
    let Some(index) = port.slots.iter().position(|slot| slot.state == FREE) else {
        return None;
    };
    port.next_seq = port.next_seq.wrapping_add(1).max(1);
    let seq = port.next_seq;
    let slot = &mut port.slots[index];
    slot.write[..bytes.len()].copy_from_slice(bytes);
    slot.write_len = bytes.len();
    slot.read_len = 0;
    slot.seq = seq;
    slot.sender = sender;
    slot.state = REQUEST;
    Some(seq)
}

/// Server side: copies the oldest untaken request into `out`, marks it taken
/// and returns `(seq, len)`. A taken request is only released by `complete`.
pub fn take_write(out: &mut [u8]) -> Option<(u64, u64, usize)> {
    let mut port = PORT.lock();
    let mut chosen: Option<usize> = None;
    for (index, slot) in port.slots.iter().enumerate() {
        if slot.state != REQUEST || slot.write_len > out.len() {
            continue;
        }
        match chosen {
            None => chosen = Some(index),
            Some(best) if slot.seq < port.slots[best].seq => chosen = Some(index),
            _ => {}
        }
    }
    let index = chosen?;
    let slot = &mut port.slots[index];
    out[..slot.write_len].copy_from_slice(&slot.write[..slot.write_len]);
    slot.state = TAKEN;
    Some((slot.seq, slot.sender, slot.write_len))
}

/// Server side: publishes the reply for `seq`.
pub fn complete(seq: u64, bytes: &[u8]) -> bool {
    if bytes.len() > MAX_BUFFER {
        return false;
    }
    let mut port = PORT.lock();
    let Some(slot) = port
        .slots
        .iter_mut()
        .find(|slot| slot.seq == seq && matches!(slot.state, REQUEST | TAKEN))
    else {
        return false;
    };
    slot.read[..bytes.len()].copy_from_slice(bytes);
    slot.read_len = bytes.len();
    slot.state = DONE;
    true
}

/// Client side: waits until the server completes `seq` or dies. Returns false
/// on timeout so the syscall can report `EAGAIN` instead of blocking forever.
pub fn wait_done(seq: u64) -> bool {
    for _ in 0..WAIT_TICKS {
        {
            let port = PORT.lock();
            let Some(slot) = port.slots.iter().find(|slot| slot.seq == seq) else {
                return false;
            };
            if slot.state == DONE {
                return true;
            }
            if port.server == 0 || !crate::scheduler::task_alive(port.server) {
                return false;
            }
        }
        crate::scheduler::sleep(1);
    }
    false
}

/// Client side: block until the server completes `seq`, the server dies, or
/// the slot disappears. Blocking reads are normal for binder looper threads:
/// a `BINDER_WRITE_READ` with no write buffer must wait for the next
/// transaction instead of reporting `EAGAIN`, which libbinder treats as a
/// permanently broken connection.
pub fn wait_done_blocking(seq: u64) -> bool {
    loop {
        {
            let port = PORT.lock();
            let Some(slot) = port.slots.iter().find(|slot| slot.seq == seq) else {
                return false;
            };
            if slot.state == DONE {
                return true;
            }
            if port.server == 0 || !crate::scheduler::task_alive(port.server) {
                return false;
            }
        }
        crate::scheduler::sleep(1);
    }
}

/// Releases a request the server took but will never answer (the caller timed
/// out or the server deferred it). Without this a deferred looper read would
/// leak its slot forever.
pub fn abandon(seq: u64) -> bool {
    let mut port = PORT.lock();
    let Some(slot) = port
        .slots
        .iter_mut()
        .find(|slot| slot.seq == seq && slot.state == TAKEN)
    else {
        return false;
    };
    *slot = EMPTY_SLOT;
    true
}

/// Client side: copies the completed reply for `seq` into `out`, frees the
/// slot and returns its length.
pub fn take_read(seq: u64, out: &mut [u8]) -> Option<usize> {
    let mut port = PORT.lock();
    let slot = port
        .slots
        .iter_mut()
        .find(|slot| slot.seq == seq && slot.state == DONE)?;
    let len = slot.read_len;
    if len > out.len() {
        return None;
    }
    out[..len].copy_from_slice(&slot.read[..len]);
    *slot = EMPTY_SLOT;
    Some(len)
}
