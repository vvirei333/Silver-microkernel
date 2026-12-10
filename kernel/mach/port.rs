//! A tiny request/reply port between the kernel and one EL0 device server.
//!
//! It exists so a Linux-ABI device node can hand opaque bytes to a userspace
//! service without the kernel growing device semantics. The only state here is
//! a server task id, one in-flight buffer pair and a sequence number.
//!
//! Protocol:
//! 1. the server calls [`attach`] (one server at a time);
//! 2. a client submits a write buffer with [`submit`] and blocks in
//!    [`wait_done`] while the server is alive;
//! 3. the server copies the request with [`take_write`], processes it and calls
//!    [`complete`] with the reply bytes;
//! 4. the client copies the reply with [`take_read`].
//!
//! Binder is only the first user: the kernel never looks inside the buffers.

use crate::mutex::Mutex;

pub const MAX_BUFFER: usize = 4096;
/// Generous upper bound so a wedged server cannot hang an ioctl forever.
const WAIT_TICKS: u32 = 2000;

#[derive(Copy, Clone, Eq, PartialEq)]
enum State {
    Idle,
    Request,
    Done,
}

struct Port {
    server: u64,
    seq: u64,
    state: State,
    write_len: usize,
    read_len: usize,
    write: [u8; MAX_BUFFER],
    read: [u8; MAX_BUFFER],
}

const EMPTY: Port = Port {
    server: 0,
    seq: 0,
    state: State::Idle,
    write_len: 0,
    read_len: 0,
    write: [0; MAX_BUFFER],
    read: [0; MAX_BUFFER],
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
    port.state = State::Idle;
    port.seq = 0;
    true
}

pub fn server_alive() -> bool {
    let port = PORT.lock();
    port.server != 0 && crate::scheduler::task_alive(port.server)
}

/// Queues one request. Fails when another request is still in flight or no
/// server is attached.
pub fn submit(bytes: &[u8]) -> Option<u64> {
    if bytes.len() > MAX_BUFFER {
        return None;
    }
    let mut port = PORT.lock();
    if port.server == 0
        || !crate::scheduler::task_alive(port.server)
        || port.state != State::Idle
    {
        return None;
    }
    port.write[..bytes.len()].copy_from_slice(bytes);
    port.write_len = bytes.len();
    port.read_len = 0;
    port.seq = port.seq.wrapping_add(1).max(1);
    port.state = State::Request;
    Some(port.seq)
}

/// Server side: copies the pending request into `out`, returning `(seq, len)`.
pub fn take_write(out: &mut [u8]) -> Option<(u64, usize)> {
    let port = PORT.lock();
    if port.state != State::Request || port.write_len > out.len() {
        return None;
    }
    out[..port.write_len].copy_from_slice(&port.write[..port.write_len]);
    Some((port.seq, port.write_len))
}

/// Server side: publishes the reply for `seq`.
pub fn complete(seq: u64, bytes: &[u8]) -> bool {
    if bytes.len() > MAX_BUFFER {
        return false;
    }
    let mut port = PORT.lock();
    if port.state != State::Request || port.seq != seq {
        return false;
    }
    port.read[..bytes.len()].copy_from_slice(bytes);
    port.read_len = bytes.len();
    port.state = State::Done;
    true
}

/// Client side: waits until the server completes `seq` or dies. Returns false
/// on timeout so the syscall can report `EAGAIN` instead of blocking forever.
pub fn wait_done(seq: u64) -> bool {
    for _ in 0..WAIT_TICKS {
        {
            let port = PORT.lock();
            if port.state == State::Done && port.seq == seq {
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

/// Client side: copies the completed reply into `out`, returns its length, and
/// releases the port for the next request.
pub fn take_read(out: &mut [u8]) -> Option<usize> {
    let mut port = PORT.lock();
    if port.state != State::Done {
        return None;
    }
    let len = port.read_len;
    if len > out.len() {
        return None;
    }
    out[..len].copy_from_slice(&port.read[..len]);
    port.state = State::Idle;
    port.read_len = 0;
    port.write_len = 0;
    Some(len)
}
