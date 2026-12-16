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

use alloc::vec::Vec;
use crate::mutex::Mutex;

/// Process ids (tgids) retired by the scheduler, drained by the EL0 binder
/// broker via `SYS_PORT_DEATH`. Binder death notifications are delivered from
/// this queue when the owner of a registered binder object exits.
static DEAD_PROCESSES: Mutex<Vec<u64>> = Mutex::new(Vec::new());
const MAX_DEAD_PROCESSES: usize = 128;

pub fn notify_process_death(tgid: u64) {
    if tgid == 0 {
        return;
    }
    let mut dead = DEAD_PROCESSES.lock();
    if dead.len() >= MAX_DEAD_PROCESSES {
        dead.remove(0);
    }
    dead.push(tgid);
}

pub fn take_process_death() -> Option<u64> {
    let mut dead = DEAD_PROCESSES.lock();
    if dead.is_empty() {
        None
    } else {
        Some(dead.remove(0))
    }
}

/// Drops every pending port request submitted by a retired task, freeing its
/// slot after a process dies while parked in a read ioctl.
pub fn drop_task(task_id: u64) {
    let mut port = PORT.lock();
    for slot in port.slots.iter_mut() {
        if slot.seq != 0 && (slot.sender & 0xffff_ffff) == task_id {
            slot.clear();
        }
    }
}

/// Binder transactions can legitimately carry large replies (PermissionController's
/// package query returned ~189 KiB). Slot storage is allocated per in-flight
/// request instead of a fixed static array. The broker's native ELF image must
/// fit Silver's 8 MiB user-image window, so the shared cap is 320 KiB for now.
pub const MAX_BUFFER: usize = 320 * 1024;
/// In-flight requests. Enough for the binder looper threads plus a burst of
/// clients; a full queue fails the ioctl instead of overwriting a live buffer.
const SLOTS: usize = 64;
/// Generous upper bound so a wedged server cannot hang an ioctl forever.
const WAIT_TICKS: u32 = 2000;

const FREE: u8 = 0;
const REQUEST: u8 = 1;
const TAKEN: u8 = 2;
const DONE: u8 = 3;

struct Slot {
    seq: u64,
    /// Task that submitted the request. Binder delivery keys a looper read by
    /// this id.
    sender: u64,
    state: u8,
    write: Vec<u8>,
    read: Vec<u8>,
}

impl Slot {
    fn new() -> Self {
        Self {
            seq: 0,
            sender: 0,
            state: FREE,
            write: Vec::new(),
            read: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.seq = 0;
        self.sender = 0;
        self.state = FREE;
        self.write.clear();
        self.read.clear();
    }
}

struct Port {
    server: u64,
    next_seq: u64,
    slots: Vec<Slot>,
}

impl Port {
    const fn new() -> Self {
        Self {
            server: 0,
            next_seq: 0,
            slots: Vec::new(),
        }
    }

    fn ensure_slots(&mut self) {
        if self.slots.is_empty() {
            for _ in 0..SLOTS {
                self.slots.push(Slot::new());
            }
        }
    }
}

static PORT: Mutex<Port> = Mutex::new(Port::new());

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
    port.slots.clear();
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
    port.ensure_slots();
    let Some(index) = port.slots.iter().position(|slot| slot.state == FREE) else {
        return None;
    };
    port.next_seq = port.next_seq.wrapping_add(1).max(1);
    let seq = port.next_seq;
    let slot = &mut port.slots[index];
    slot.write.clear();
    slot.write.extend_from_slice(bytes);
    slot.read.clear();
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
        if slot.state != REQUEST || slot.write.len() > out.len() {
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
    let write_len = slot.write.len();
    out[..write_len].copy_from_slice(&slot.write[..write_len]);
    slot.state = TAKEN;
    Some((slot.seq, slot.sender, write_len))
}

/// Like [`take_write`], but allocates only the exact request size. The
/// binder fetch syscall runs even when the queue is idle; asking for a 1 MiB
/// scratch Vec on every poll would churn the kernel heap continuously.
pub fn take_write_vec(out: &mut Vec<u8>) -> Option<(u64, u64, usize)> {
    let mut port = PORT.lock();
    let mut chosen: Option<usize> = None;
    for (index, slot) in port.slots.iter().enumerate() {
        if slot.state != REQUEST {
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
    let len = slot.write.len();
    out.clear();
    out.extend_from_slice(&slot.write[..len]);
    slot.state = TAKEN;
    Some((slot.seq, slot.sender, len))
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
    slot.read.clear();
    slot.read.extend_from_slice(bytes);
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
    slot.clear();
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
    let len = slot.read.len();
    if len > out.len() {
        return None;
    }
    out[..len].copy_from_slice(&slot.read[..len]);
    slot.clear();
    Some(len)
}

/// Like [`take_read`] but allocates exactly the completed reply size, so a
/// large port buffer does not force every binder ioctl to pin a 64 KiB kernel
/// heap allocation while dozens of threads are blocked.
pub fn take_read_vec(seq: u64) -> Option<alloc::vec::Vec<u8>> {
    let mut port = PORT.lock();
    let slot = port
        .slots
        .iter_mut()
        .find(|slot| slot.seq == seq && slot.state == DONE)?;
    let len = slot.read.len();
    let mut out = alloc::vec![0_u8; len];
    out.copy_from_slice(&slot.read[..len]);
    slot.clear();
    Some(out)
}
