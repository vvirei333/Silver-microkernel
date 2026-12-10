//! Android personality skeleton on top of the native Silver mailbox IPC.
//!
//! The kernel stays Android-agnostic: this module lives in EL0, speaks the
//! same `send`/`receive` ABI as every other native service, and frames its
//! messages with [`android_proto`]. Components:
//!
//! - [`ServiceManager`] — the `servicemanager` analogue: services register a
//!   name and receive a handle, clients resolve handles, and transactions are
//!   relayed to the owner with the caller's identity preserved.
//! - [`Client`] — request/reply client for the manager and for any service.
//! - [`Server`] + [`Handler`] — the receiving half a service implements.
//!
//! Still missing (deliberately, see `docs/ANDROID_PERSONALITY.md`):
//! payload sharing through a memory object, capability transfer inside a
//! transaction, and timeouts for unanswered relays.

use crate::{ipc, syscall};

pub const SERVICE_NAME: &str = "android.servicemanager";
/// Longest service name the skeleton accepts.
pub const NAME_MAX: usize = 32;
const MAX_SERVICES: usize = 16;
const REPLY_TIMEOUT_TICKS: u64 = 500;
/// Largest buffer a shared transaction may reference (1 MiB).
const MAX_SHARED_BUFFER: usize = 1 << 20;

/// Sends one payload to `target` as a sequence of protocol frames.
pub fn send_frames(target: u64, kind: android_proto::Kind, txn: u32, payload: &[u8]) -> bool {
    let mut offset = 0;
    loop {
        let mut bytes = [0_u8; android_proto::FRAME_LEN];
        match android_proto::next_frame(kind, txn, payload, offset, &mut bytes) {
            Ok(next) => offset = next,
            Err(_) => return false,
        }
        if !syscall::send(target, &ipc::Message::new(syscall::task_id(), &bytes)) {
            return false;
        }
        if offset >= payload.len() {
            return true;
        }
    }
}

fn reply(target: u64, kind: android_proto::Kind, txn: u32, payload: &[u8]) {
    let _ = send_frames(target, kind, txn, payload);
}

/// Result of feeding one frame into a sender's reassembler.
enum Assembly {
    Partial,
    Done(usize),
    Bad,
    Busy,
}

#[derive(Copy, Clone)]
struct Registration {
    name: [u8; NAME_MAX],
    name_len: u8,
    task: u64,
    handle: u32,
    used: bool,
}

impl Registration {
    const EMPTY: Self = Self {
        name: [0; NAME_MAX],
        name_len: 0,
        task: 0,
        handle: 0,
        used: false,
    };

    fn name(&self) -> &[u8] {
        &self.name[..self.name_len as usize]
    }
}

const POOL_BLOCKS: usize = 8;
const POOL_BLOCK: usize = 4096;
const POOL_BYTES: usize = POOL_BLOCKS * POOL_BLOCK;

/// Fixed shared-memory pool owned by the manager. Personality tasks describe
/// the buffer they want; the manager allocates a block, leases it to them, and
/// later leases the same range to a service when a shared transaction names
/// it. Only the manager needs `CAP_MMIO`.
struct Pool {
    physical: u64,
    owners: [u64; POOL_BLOCKS],
    ready: bool,
}

impl Pool {
    const fn new() -> Self {
        Self {
            physical: 0,
            owners: [0; POOL_BLOCKS],
            ready: false,
        }
    }

    fn init(&mut self) -> bool {
        if self.ready {
            return true;
        }
        let Some((_virtual, physical)) = syscall::alloc_dma(POOL_BYTES as u64) else {
            return false;
        };
        self.physical = physical;
        self.ready = true;
        true
    }

    fn alloc(&mut self, owner: u64, size: usize) -> Option<(u64, u32)> {
        if size == 0 || size > POOL_BLOCK || !self.init() {
            return None;
        }
        let index = self.owners.iter().position(|&entry| entry == 0)?;
        self.owners[index] = owner;
        Some((self.physical + (index * POOL_BLOCK) as u64, size as u32))
    }

    fn owns(&self, owner: u64, physical: u64, size: u32) -> bool {
        if !self.ready || size == 0 || size as usize > POOL_BLOCK {
            return false;
        }
        let base = self.physical;
        if physical < base {
            return false;
        }
        let offset = physical - base;
        if offset % POOL_BLOCK as u64 != 0 || offset as usize >= POOL_BYTES {
            return false;
        }
        let index = offset as usize / POOL_BLOCK;
        self.owners[index] == owner && size as usize <= POOL_BLOCK
    }

    fn release(&mut self, owner: u64, physical: u64) {
        if !self.ready || physical < self.physical {
            return;
        }
        let offset = physical - self.physical;
        if offset % POOL_BLOCK as u64 != 0 || offset as usize >= POOL_BYTES {
            return;
        }
        let index = offset as usize / POOL_BLOCK;
        if self.owners[index] == owner {
            self.owners[index] = 0;
        }
    }

    fn reclaim(&mut self, alive: fn(u64) -> bool) {
        for owner in self.owners.iter_mut() {
            if *owner != 0 && !alive(*owner) {
                *owner = 0;
            }
        }
    }
}

/// The Android service manager. It registers with Scout so native and Android
/// components can find it by name.
pub struct ServiceManager {
    services: [Registration; MAX_SERVICES],
    next_handle: u32,
    inbox: android_proto::Inbox<4>,
    relays: android_proto::RelayTable,
    pool: Pool,
    /// Transaction id source for oneway binder frames (no relay entry).
    binder_txn: u32,
}

impl ServiceManager {
    pub const fn new() -> Self {
        Self {
            services: [Registration::EMPTY; MAX_SERVICES],
            next_handle: 1,
            inbox: android_proto::Inbox::new(),
            relays: android_proto::RelayTable::new(),
            pool: Pool::new(),
            binder_txn: 1,
        }
    }

    pub fn run(&mut self) -> ! {
        self.pool.init();
        syscall::klog(b"ANDROID: SERVICEMANAGER READY\r\n");
        let mut message = ipc::Message::new(0, b"");
        loop {
            if !syscall::receive(&mut message) {
                continue;
            }
            // A caller that exited leaves no relay or buffer behind.
            self.relays.cancel_if(syscall::task_alive);
            self.pool.reclaim(syscall::task_alive);
            let sender = message.sender;
            let frame = match android_proto::Frame::decode(&message.payload) {
                Ok(frame) => frame,
                Err(_) => {
                    reply(sender, android_proto::Kind::Error, 0, b"EPROTO");
                    continue;
                }
            };
            let mut payload = [0_u8; android_proto::MAX_PAYLOAD];
            let assembly = {
                match self.inbox.slot(sender) {
                    None => Assembly::Busy,
                    Some(reassembler) => match reassembler.push(&frame) {
                        Ok(None) => Assembly::Partial,
                        Ok(Some(_)) => {
                            let len = reassembler.payload().len();
                            payload[..len].copy_from_slice(reassembler.payload());
                            Assembly::Done(len)
                        }
                        Err(_) => Assembly::Bad,
                    },
                }
            };
            let len = match assembly {
                Assembly::Partial => continue,
                Assembly::Done(len) => {
                    self.inbox.release(sender);
                    len
                }
                Assembly::Bad => {
                    self.inbox.release(sender);
                    reply(sender, android_proto::Kind::Error, frame.txn, b"EPROTO");
                    continue;
                }
                Assembly::Busy => {
                    reply(sender, android_proto::Kind::Error, frame.txn, b"EBUSY");
                    continue;
                }
            };
            let kind = frame.kind;
            let txn = frame.txn;

            match kind {
                // A reply from a service is relayed to the original caller
                // with the caller's own transaction id.
                android_proto::Kind::Reply
                | android_proto::Kind::Error
                | android_proto::Kind::Binder => {
                    match self.relays.take(txn, sender) {
                        Some(relay) => {
                            reply(relay.caller, kind, relay.caller_txn, &payload[..len]);
                        }
                        // A Binder frame with no relay is a caller request:
                        // it goes through the normal forward path.
                        None if kind == android_proto::Kind::Binder => {
                            self.forward(sender, txn, kind, &payload[..len]);
                        }
                        None => reply(sender, android_proto::Kind::Error, txn, b"EUNEXPECTED"),
                    }
                }
                android_proto::Kind::Transact
                | android_proto::Kind::TransactShared
                | android_proto::Kind::TransactHandle
                | android_proto::Kind::Binder => {
                    self.forward(sender, txn, kind, &payload[..len]);
                }
                android_proto::Kind::Hello => {
                    reply(sender, android_proto::Kind::Reply, txn, b"ANDROID-1");
                }
                android_proto::Kind::Register => {
                    match self.register(sender, &payload[..len]) {
                        Ok(handle) => {
                            let mut out = [0_u8; 4];
                            android_proto::put_u32(&mut out, handle);
                            reply(sender, android_proto::Kind::Reply, txn, &out);
                        }
                        Err(text) => reply(sender, android_proto::Kind::Error, txn, text),
                    }
                }
                android_proto::Kind::Lookup => match self.lookup(&payload[..len]) {
                    Some((task, handle)) => {
                        let mut out = [0_u8; 12];
                        android_proto::put_u64(&mut out, task);
                        android_proto::put_u32(&mut out[8..], handle);
                        reply(sender, android_proto::Kind::Reply, txn, &out);
                    }
                    None => reply(sender, android_proto::Kind::Error, txn, b"ENOENT"),
                },
                android_proto::Kind::AllocBuffer => {
                    let size = android_proto::get_u32(&payload[..len]).unwrap_or(0) as usize;
                    match self.pool.alloc(sender, size) {
                        Some((physical, granted)) => {
                            if syscall::dma_grant_self(sender, physical, granted as u64) {
                                let mut out = [0_u8; 12];
                                android_proto::put_u64(&mut out, physical);
                                android_proto::put_u32(&mut out[8..], granted);
                                reply(sender, android_proto::Kind::Reply, txn, &out);
                            } else {
                                self.pool.release(sender, physical);
                                reply(sender, android_proto::Kind::Error, txn, b"ENOSPC");
                            }
                        }
                        None => reply(sender, android_proto::Kind::Error, txn, b"ENOMEM"),
                    }
                }
                android_proto::Kind::Unregister => {
                    let ok = self.unregister(sender, &payload[..len]);
                    let (kind, text): (android_proto::Kind, &[u8]) = if ok {
                        (android_proto::Kind::Reply, b"")
                    } else {
                        (android_proto::Kind::Error, b"ENOENT")
                    };
                    reply(sender, kind, txn, text);
                }
            }
        }
    }

    fn forward(
        &mut self,
        caller: u64,
        caller_txn: u32,
        kind: android_proto::Kind,
        payload: &[u8],
    ) {
        let Some(handle) = android_proto::get_u32(payload) else {
            reply(caller, android_proto::Kind::Error, caller_txn, b"EINVAL");
            return;
        };
        let min_len = match kind {
            android_proto::Kind::TransactShared | android_proto::Kind::TransactHandle => 20,
            android_proto::Kind::Binder => 4 + android_proto::binder::HEADER_LEN,
            _ => 8,
        };
        if payload.len() < min_len {
            reply(caller, android_proto::Kind::Error, caller_txn, b"EINVAL");
            return;
        }
        if kind == android_proto::Kind::TransactShared {
            let len = android_proto::get_u32(&payload[16..]).unwrap_or(0);
            // The forwarder bounds the buffer so a client cannot ask a service
            // to map an arbitrary huge physical range.
            if len == 0 || len as usize > MAX_SHARED_BUFFER {
                reply(caller, android_proto::Kind::Error, caller_txn, b"EINVAL");
                return;
            }
        }
        let Some(target) = self
            .services
            .iter()
            .find(|entry| entry.used && entry.handle == handle)
            .map(|entry| entry.task)
        else {
            reply(caller, android_proto::Kind::Error, caller_txn, b"ENOENT");
            return;
        };
        if !syscall::task_alive(target) {
            if kind == android_proto::Kind::Binder {
                // Binder answers a dead target with BR_DEAD_REPLY; a oneway
                // call is simply dropped.
                if let Ok(header) = android_proto::binder::TxHeader::decode(&payload[4..]) {
                    if header.oneway() {
                        return;
                    }
                    let dead = android_proto::binder::TxHeader {
                        command: android_proto::binder::BR_DEAD_REPLY,
                        code: header.code,
                        flags: 0,
                        sender_pid: 0,
                        data_size: 0,
                        offsets: 0,
                    };
                    reply(caller, android_proto::Kind::Binder, caller_txn, &dead.encode());
                    return;
                }
            }
            reply(caller, android_proto::Kind::Error, caller_txn, b"EDEAD");
            return;
        }
        if kind == android_proto::Kind::Binder {
            if let Ok(header) = android_proto::binder::TxHeader::decode(&payload[4..]) {
                if header.oneway() {
                    let txn = self.binder_txn;
                    self.binder_txn = self.binder_txn.wrapping_add(1).max(1);
                    let _ = send_frames(target, kind, txn, &payload[4..]);
                    return;
                }
            }
        }
        if kind == android_proto::Kind::TransactShared {
            // The manager owns the pool, so it is the one that can lease the
            // exact range to the service. A caller cannot point a service at
            // memory it was never granted.
            let physical = android_proto::get_u64(&payload[8..]).unwrap_or(0);
            let length = android_proto::get_u32(&payload[16..]).unwrap_or(0);
            if !self.pool.owns(caller, physical, length)
                || !syscall::dma_grant_self(target, physical, length as u64)
            {
                reply(caller, android_proto::Kind::Error, caller_txn, b"EPERM");
                return;
            }
        }
        let Some(sm_txn) = self.relays.begin(caller, caller_txn, target) else {
            reply(caller, android_proto::Kind::Error, caller_txn, b"EBUSY");
            return;
        };
        // Forwarded payloads: inline `[code][data]`, shared
        // `[code][paddr][len]`. The relay id identifies the transaction on the
        // wire so the caller's id namespace stays private.
        let forwarded = match kind {
            android_proto::Kind::TransactShared => &payload[4..20],
            _ => &payload[4..],
        };
        if !send_frames(target, kind, sm_txn, forwarded) {
            self.relays.abort(sm_txn);
            reply(caller, android_proto::Kind::Error, caller_txn, b"EDEAD");
        }
    }

    fn register(&mut self, owner: u64, name: &[u8]) -> Result<u32, &'static [u8]> {
        if name.is_empty() || name.len() > NAME_MAX {
            return Err(b"EINVAL");
        }
        if self
            .services
            .iter()
            .any(|entry| entry.used && entry.name() == name)
        {
            return Err(b"EEXIST");
        }
        let Some(entry) = self.services.iter_mut().find(|entry| !entry.used) else {
            return Err(b"ENOSPC");
        };
        entry.name[..name.len()].copy_from_slice(name);
        entry.name_len = name.len() as u8;
        entry.task = owner;
        entry.handle = self.next_handle;
        entry.used = true;
        self.next_handle = self.next_handle.wrapping_add(1).max(1);
        Ok(entry.handle)
    }

    fn lookup(&self, name: &[u8]) -> Option<(u64, u32)> {
        self.services
            .iter()
            .find(|entry| entry.used && entry.name() == name)
            .map(|entry| (entry.task, entry.handle))
    }

    fn unregister(&mut self, owner: u64, name: &[u8]) -> bool {
        let Some(entry) = self
            .services
            .iter_mut()
            .find(|entry| entry.used && entry.name() == name)
        else {
            return false;
        };
        if entry.task != owner {
            return false;
        }
        entry.used = false;
        true
    }
}

impl Default for ServiceManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Client side of the manager protocol.
pub struct Client {
    server: u64,
    next_txn: u32,
    buffer: [u8; android_proto::MAX_PAYLOAD],
}

impl Client {
    /// Resolves the service manager through Scout.
    pub fn connect() -> Option<Self> {
        let server = syscall::lookup(SERVICE_NAME)?;
        Some(Self {
            server,
            next_txn: 1,
            buffer: [0; android_proto::MAX_PAYLOAD],
        })
    }

    /// Sends one request and waits for the matching reply. Returns
    /// `(kind, payload)` where `kind` is `Reply` or `Error`.
    pub fn request(
        &mut self,
        kind: android_proto::Kind,
        payload: &[u8],
    ) -> Option<(android_proto::Kind, &[u8])> {
        let txn = self.next_txn;
        self.next_txn = self.next_txn.wrapping_add(1).max(1);
        if !send_frames(self.server, kind, txn, payload) {
            return None;
        }
        let mut reassembler = android_proto::Reassembler::new();
        let mut message = ipc::Message::new(0, b"");
        loop {
            match syscall::receive_timeout(&mut message, REPLY_TIMEOUT_TICKS) {
                Ok(()) => {}
                Err(_) => return None,
            }
            let frame = android_proto::Frame::decode(&message.payload).ok()?;
            if frame.txn != txn {
                continue;
            }
            let complete = reassembler.push(&frame).ok()?;
            let Some((kind, _)) = complete else {
                continue;
            };
            let len = reassembler.payload().len();
            self.buffer[..len].copy_from_slice(reassembler.payload());
            return Some((kind, &self.buffer[..len]));
        }
    }

    pub fn hello(&mut self) -> bool {
        matches!(
            self.request(android_proto::Kind::Hello, b""),
            Some((android_proto::Kind::Reply, _))
        )
    }

    pub fn register(&mut self, name: &str) -> Option<u32> {
        if name.len() > NAME_MAX {
            return None;
        }
        let (kind, payload) = self.request(android_proto::Kind::Register, name.as_bytes())?;
        if kind != android_proto::Kind::Reply {
            return None;
        }
        android_proto::get_u32(payload)
    }

    pub fn lookup(&mut self, name: &str) -> Option<(u64, u32)> {
        if name.len() > NAME_MAX {
            return None;
        }
        let (kind, payload) = self.request(android_proto::Kind::Lookup, name.as_bytes())?;
        if kind != android_proto::Kind::Reply {
            return None;
        }
        Some((
            android_proto::get_u64(payload)?,
            android_proto::get_u32(payload.get(8..)?)?,
        ))
    }

    pub fn unregister(&mut self, name: &str) -> bool {
        if name.len() > NAME_MAX {
            return false;
        }
        matches!(
            self.request(android_proto::Kind::Unregister, name.as_bytes()),
            Some((android_proto::Kind::Reply, _))
        )
    }

    /// Sends a transaction to the service behind `handle` through the manager.
    pub fn transact(
        &mut self,
        handle: u32,
        code: u32,
        data: &[u8],
    ) -> Option<(android_proto::Kind, &[u8])> {
        let len = 8 + data.len();
        if len > android_proto::MAX_PAYLOAD {
            return None;
        }
        let mut payload = [0_u8; android_proto::MAX_PAYLOAD];
        android_proto::put_u32(&mut payload, handle);
        android_proto::put_u32(&mut payload[4..], code);
        payload[8..len].copy_from_slice(data);
        self.request(android_proto::Kind::Transact, &payload[..len])
    }

    /// Sends a transaction whose payload lives in an already-granted shared
    /// buffer. The caller keeps ownership; the service maps the range through
    /// its DMA lease and reads it directly.
    pub fn transact_shared(
        &mut self,
        handle: u32,
        code: u32,
        physical: u64,
        length: u32,
    ) -> Option<(android_proto::Kind, &[u8])> {
        let mut payload = [0_u8; 20];
        android_proto::put_u32(&mut payload, handle);
        android_proto::put_u32(&mut payload[4..], code);
        android_proto::put_u64(&mut payload[8..], physical);
        android_proto::put_u32(&mut payload[16..], length);
        self.request(android_proto::Kind::TransactShared, &payload)
    }

    /// Task id of the manager itself. A capability the manager leased from
    /// the heap carries this id as its target.
    pub fn server_id(&self) -> u64 {
        self.server
    }

    /// Asks the manager's heap for a shared buffer. The manager keeps the
    /// physical run and leases the range to us; services receive their own
    /// lease when a shared transaction names it.
    pub fn alloc_buffer(&mut self, size: u32) -> Option<(u64, u32)> {
        let mut payload = [0_u8; 4];
        android_proto::put_u32(&mut payload, size);
        let (kind, reply) = self.request(android_proto::Kind::AllocBuffer, &payload)?;
        if kind != android_proto::Kind::Reply {
            return None;
        }
        Some((
            android_proto::get_u64(reply)?,
            android_proto::get_u32(reply.get(8..)?)?,
        ))
    }

    /// Sends a binder-lite message (`android_proto::binder`) to `handle`.
    pub fn binder_transact(
        &mut self,
        handle: u32,
        message: &[u8],
    ) -> Option<(android_proto::Kind, &[u8])> {
        let end = 4 + message.len();
        if end > android_proto::MAX_PAYLOAD {
            return None;
        }
        let mut payload = [0_u8; android_proto::MAX_PAYLOAD];
        android_proto::put_u32(&mut payload, handle);
        payload[4..end].copy_from_slice(message);
        self.request(android_proto::Kind::Binder, &payload[..end])
    }

    /// Sends a oneway binder-lite message. No reply is awaited; the manager
    /// drops it silently if the target is gone (binder semantics).
    pub fn binder_transact_oneway(&mut self, handle: u32, message: &[u8]) -> bool {
        let end = 4 + message.len();
        if end > android_proto::MAX_PAYLOAD {
            return false;
        }
        let txn = self.next_txn;
        self.next_txn = self.next_txn.wrapping_add(1).max(1);
        let mut payload = [0_u8; android_proto::MAX_PAYLOAD];
        android_proto::put_u32(&mut payload, handle);
        payload[4..end].copy_from_slice(message);
        send_frames(self.server, android_proto::Kind::Binder, txn, &payload[..end])
    }

    /// Sends a transaction that names a capability delegated beforehand with
    /// `SYS_CAP_GRANT`/`SYS_DMA_GRANT_SELF`. The service resolves it from its
    /// own table; the id is never sent over the wire.
    pub fn transact_handle(
        &mut self,
        handle: u32,
        code: u32,
        source: u64,
        rights: u32,
        data: &[u8],
    ) -> Option<(android_proto::Kind, &[u8])> {
        let end = 20 + data.len();
        if end > android_proto::MAX_PAYLOAD {
            return None;
        }
        let mut payload = [0_u8; android_proto::MAX_PAYLOAD];
        android_proto::put_u32(&mut payload, handle);
        android_proto::put_u32(&mut payload[4..], code);
        android_proto::put_u64(&mut payload[8..], source);
        android_proto::put_u32(&mut payload[16..], rights);
        payload[20..end].copy_from_slice(data);
        self.request(android_proto::Kind::TransactHandle, &payload[..end])
    }
}

/// What a service implements to receive transactions.
pub trait Handler {
    /// Handles one transaction and writes the reply into `out`. Return the
    /// reply length; `0` is a valid empty reply.
    fn transact(&mut self, code: u32, data: &[u8], out: &mut [u8]) -> usize;

    /// Handles a transaction whose payload was mapped from a shared buffer.
    /// The default forwards to the inline path so a service that does not
    /// care where the bytes came from needs no extra code.
    fn transact_shared(&mut self, code: u32, data: &[u8], out: &mut [u8]) -> usize {
        self.transact(code, data, out)
    }

    /// Handles a transaction that names a delegated capability. `cap` is the
    /// id the service's own table resolved through `SYS_CAP_FIND`; the wire
    /// only supplied the target task id and the requested rights.
    fn transact_handle(
        &mut self,
        code: u32,
        _cap: u64,
        _rights: u32,
        data: &[u8],
        out: &mut [u8],
    ) -> usize {
        self.transact(code, data, out)
    }

    /// Handles a binder-lite message. The default forwards the binder code
    /// and payload to the inline handler, so a service opts into binder
    /// semantics by overriding this.
    fn transact_binder(
        &mut self,
        header: &android_proto::binder::TxHeader,
        data: &[u8],
        out: &mut [u8],
    ) -> usize {
        self.transact(header.code, data, out)
    }
}

/// Receiving half of a service: reassembles transactions addressed to this
/// task and answers them. Runs forever.
pub struct Server {
    inbox: android_proto::Inbox<4>,
}

impl Server {
    pub const fn new() -> Self {
        Self {
            inbox: android_proto::Inbox::new(),
        }
    }

    pub fn run<H: Handler>(&mut self, handler: &mut H) -> ! {
        syscall::print("ANDROID: SERVICE READY\r\n");
        let mut message = ipc::Message::new(0, b"");
        loop {
            if !syscall::receive(&mut message) {
                continue;
            }
            let sender = message.sender;
            let frame = match android_proto::Frame::decode(&message.payload) {
                Ok(frame) => frame,
                Err(_) => continue,
            };
            let txn = frame.txn;
            let mut data = [0_u8; android_proto::MAX_PAYLOAD];
            let assembly = {
                match self.inbox.slot(sender) {
                    None => Assembly::Busy,
                    Some(reassembler) => match reassembler.push(&frame) {
                        Ok(None) => Assembly::Partial,
                        Ok(Some(_)) => {
                            let len = reassembler.payload().len();
                            data[..len].copy_from_slice(reassembler.payload());
                            Assembly::Done(len)
                        }
                        Err(_) => Assembly::Bad,
                    },
                }
            };
            let len = match assembly {
                Assembly::Partial => continue,
                Assembly::Done(len) => {
                    self.inbox.release(sender);
                    len
                }
                Assembly::Bad => {
                    self.inbox.release(sender);
                    reply(sender, android_proto::Kind::Error, txn, b"EPROTO");
                    continue;
                }
                Assembly::Busy => {
                    reply(sender, android_proto::Kind::Error, txn, b"EBUSY");
                    continue;
                }
            };
            match frame.kind {
                android_proto::Kind::Transact => {
                    let code = android_proto::get_u32(&data[..len]).unwrap_or(0);
                    let body = if len >= 4 { &data[4..len] } else { &[][..] };
                    let mut out = [0_u8; android_proto::MAX_PAYLOAD];
                    let out_len = handler.transact(code, body, &mut out);
                    reply(sender, android_proto::Kind::Reply, txn, &out[..out_len]);
                }
                android_proto::Kind::TransactShared => {
                    if len < 16 {
                        reply(sender, android_proto::Kind::Error, txn, b"EINVAL");
                        continue;
                    }
                    let Some(code) = android_proto::get_u32(&data[..len]) else {
                        reply(sender, android_proto::Kind::Error, txn, b"EINVAL");
                        continue;
                    };
                    let Some(paddr) = android_proto::get_u64(&data[4..]) else {
                        reply(sender, android_proto::Kind::Error, txn, b"EINVAL");
                        continue;
                    };
                    let size = android_proto::get_u32(&data[12..]).unwrap_or(0) as usize;
                    if size == 0 || size > MAX_SHARED_BUFFER {
                        reply(sender, android_proto::Kind::Error, txn, b"EINVAL");
                        continue;
                    }
                    let Some(vaddr) = syscall::map_phys(paddr, size as u64) else {
                        reply(sender, android_proto::Kind::Error, txn, b"EFAULT");
                        continue;
                    };
                    let shared =
                        unsafe { core::slice::from_raw_parts(vaddr as *const u8, size) };
                    let mut out = [0_u8; android_proto::MAX_PAYLOAD];
                    let out_len = handler.transact_shared(code, shared, &mut out);
                    let _ = syscall::munmap(vaddr as usize, size);
                    reply(sender, android_proto::Kind::Reply, txn, &out[..out_len]);
                }
                android_proto::Kind::TransactHandle => {
                    if len < 16 {
                        reply(sender, android_proto::Kind::Error, txn, b"EINVAL");
                        continue;
                    }
                    let code = android_proto::get_u32(&data[..len]).unwrap_or(0);
                    let source = android_proto::get_u64(&data[4..]).unwrap_or(0);
                    let rights = android_proto::get_u32(&data[12..]).unwrap_or(0);
                    let Some(cap) = syscall::cap_find(source, rights) else {
                        // The caller did not delegate this right to us, so the
                        // wire claim is refused instead of trusted.
                        reply(sender, android_proto::Kind::Error, txn, b"EPERM");
                        continue;
                    };
                    let body = if len > 16 { &data[16..len] } else { &[][..] };
                    let mut out = [0_u8; android_proto::MAX_PAYLOAD];
                    let out_len = handler.transact_handle(code, cap, rights, body, &mut out);
                    reply(sender, android_proto::Kind::Reply, txn, &out[..out_len]);
                }
                android_proto::Kind::Binder => {
                    use android_proto::binder;
                    let header = match binder::TxHeader::decode(&data[..len]) {
                        Ok(header) if binder::message_len(&header) == Some(len) => header,
                        _ => {
                            reply(sender, android_proto::Kind::Error, txn, b"EINVAL");
                            continue;
                        }
                    };
                    let body_start = binder::HEADER_LEN;
                    let body_end = body_start + header.data_size as usize;
                    // Offsets must point into the parcel, never past it.
                    if binder::validate_offsets(&data[body_start..body_end], &data[body_end..len])
                        .is_err()
                    {
                        reply(sender, android_proto::Kind::Error, txn, b"EBADOFFSET");
                        continue;
                    }
                    let mut out = [0_u8; android_proto::MAX_PAYLOAD];
                    let out_len = handler.transact_binder(&header, &data[body_start..body_end], &mut out);
                    if !header.oneway() {
                        reply(sender, android_proto::Kind::Binder, txn, &out[..out_len]);
                    }
                }
                android_proto::Kind::Hello => {
                    reply(sender, android_proto::Kind::Reply, txn, b"ANDROID-1");
                }
                _ => {
                    reply(sender, android_proto::Kind::Error, txn, b"EPROTO");
                }
            }
        }
    }
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}
