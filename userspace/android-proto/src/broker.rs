//! A transport-agnostic binder broker for the Phase 6 shim.
//!
//! This is the piece between the Linux-binder uapi codec and the native Silver
//! services. It owns a small handle table and turns a `BINDER_WRITE_READ`
//! request into driver replies. It does not know about the kernel, the VM, or
//! Android: a later `/dev/binder` bridge feeds it bytes, and a service adapter
//! implements [`Handler`].
//!
//! The model is deliberately smaller than the kernel binder driver:
//!
//! - a transaction to a registered handle is delivered synchronously to the
//!   handler, which fills the reply parcel;
//! - `TF_ONE_WAY` still produces `BR_TRANSACTION_COMPLETE` but no `BR_REPLY`;
//! - an unknown or dead handle produces `BR_DEAD_REPLY`;
//! - malformed commands produce `BR_FAILED_REPLY` (or an [`ParseError`] when
//!   the buffer itself is truncated).
//!
//! Full looper/threaded delivery, death notifications and object translation
//! stay on the roadmap; this table is the stable shape those features plug
//! into.

#![allow(dead_code)]

use crate::binder_uapi::{
    Command, ParseError, ReadWriter, TransactionData, WriteCursor, BC_ENTER_LOOPER, BC_EXIT_LOOPER,
    BC_REPLY, BC_TRANSACTION, BR_DEAD_REPLY, BR_FAILED_REPLY, BR_NOOP, BR_REPLY,
    BR_TRANSACTION_COMPLETE, FLAT_TYPE_BINDER, FLAT_TYPE_FD, FLAT_TYPE_HANDLE, FLAT_TYPE_WEAK_BINDER,
    FLAT_TYPE_WEAK_HANDLE, TF_ONE_WAY,
};

pub const MAX_ENDPOINTS: usize = 16;

/// Called for an incoming transaction. `cookie` is the endpoint's opaque state
/// (for example the native task id), `code`/`input` are the parcel, and the
/// return value is the number of bytes written to `output`.
pub type Handler = fn(cookie: u64, code: u32, input: &[u8], output: &mut [u8]) -> usize;

#[derive(Copy, Clone)]
struct Endpoint {
    handle: u32,
    cookie: u64,
    handler: Handler,
    alive: bool,
}

const EMPTY_ENDPOINT: Endpoint = Endpoint {
    handle: 0,
    cookie: 0,
    handler: |_, _, _, _| 0,
    alive: false,
};

pub struct Broker {
    endpoints: [Endpoint; MAX_ENDPOINTS],
    /// The AOSP context manager (binder handle 0) lives inside the broker.
    services: crate::aosp::ServiceManager,
}

impl Broker {
    pub const fn new() -> Self {
        Self {
            endpoints: [EMPTY_ENDPOINT; MAX_ENDPOINTS],
            services: crate::aosp::ServiceManager::new(),
        }
    }

    /// Registers `handle`. Refuses zero (the context manager is not a normal
    /// handle) and duplicates.
    pub fn register(&mut self, handle: u32, cookie: u64, handler: Handler) -> bool {
        if handle == 0 || self.endpoints.iter().any(|e| e.alive && e.handle == handle) {
            return false;
        }
        let Some(slot) = self.endpoints.iter_mut().find(|e| !e.alive) else {
            return false;
        };
        *slot = Endpoint {
            handle,
            cookie,
            handler,
            alive: true,
        };
        true
    }

    pub fn unregister(&mut self, handle: u32) -> bool {
        let Some(slot) = self
            .endpoints
            .iter_mut()
            .find(|e| e.alive && e.handle == handle)
        else {
            return false;
        };
        slot.alive = false;
        true
    }

    /// Registers a service name in the AOSP context manager. The broker still
    /// routes transactions to `handle`, so a name and an endpoint are two views
    /// of the same service.
    pub fn add_service(&mut self, name: crate::aosp::Name, handle: u32) -> bool {
        self.services.add(name, handle)
    }

    pub fn is_registered(&self, handle: u32) -> bool {
        self.endpoints.iter().any(|e| e.alive && e.handle == handle)
    }

    fn endpoint(&self, handle: u32) -> Option<&Endpoint> {
        self.endpoints
            .iter()
            .find(|e| e.alive && e.handle == handle)
    }

    /// Processes one `BINDER_WRITE_READ` write buffer and fills `read` with the
    /// driver replies. Returns the number of bytes written to `read`.
    pub fn write_read(&mut self, write: &[u8], read: &mut [u8]) -> Result<usize, ParseError> {
        let mut cursor = WriteCursor::new(write);
        let mut writer = ReadWriter::new(read);

        while let Some(command) = cursor.next()? {
            match command {
                Command::Transaction {
                    command,
                    data,
                    payload,
                    ..
                } => {
                    if command != BC_TRANSACTION {
                        // A reply travelling back from a service is accepted
                        // and acknowledged; the delivery side owns the rest.
                        writer.status(BR_TRANSACTION_COMPLETE)?;
                        continue;
                    }
                    writer.status(BR_TRANSACTION_COMPLETE)?;
                    if !data.is_handle() {
                        // Local-node transactions need the object table, which
                        // this broker does not model yet.
                        writer.status(BR_FAILED_REPLY)?;
                        continue;
                    }
                    let handle = data.handle();
                    if handle == 0 {
                        // AOSP context manager: addService/getService/list.
                        let mut output = [0_u8; crate::MAX_PAYLOAD];
                        let reply = TransactionData {
                            target: data.target,
                            code: data.code,
                            ..Default::default()
                        };
                        // `IBinder::PING_TRANSACTION`: libbinder sends this to
                        // confirm the context object exists. An empty reply is
                        // the correct answer.
                        if data.code == 0x5F50_4E47 {
                            if data.flags & TF_ONE_WAY == 0 {
                                writer.transaction(BR_REPLY, reply, &[], &[])?;
                            }
                            continue;
                        }
                        match self.services.transact(data.code, payload, &mut output) {
                            Some(len) => {
                                if data.flags & TF_ONE_WAY == 0 {
                                    // A reply carrying a flat_binder_object must
                                    // also carry its offsets table; without it
                                    // libbinder cannot translate the handle and
                                    // checkService()/getService() return null.
                                    let mut offset_bytes = [0_u8; 8];
                                    let offsets: &[u8] =
                                        match reply_object_offset(data.code, &output[..len]) {
                                            Some(at) => {
                                                offset_bytes[..8].copy_from_slice(
                                                    &(at as u64).to_le_bytes(),
                                                );
                                                &offset_bytes
                                            }
                                            None => &[],
                                        };
                                    writer.transaction(BR_REPLY, reply, &output[..len], offsets)?;
                                }
                            }
                            None => {
                                writer.status(BR_FAILED_REPLY)?;
                            }
                        }
                        continue;
                    }
                    let Some(endpoint) = self.endpoint(handle).copied() else {
                        writer.status(BR_DEAD_REPLY)?;
                        continue;
                    };
                    let mut output = [0_u8; crate::MAX_PAYLOAD];
                    let written =
                        (endpoint.handler)(endpoint.cookie, data.code, payload, &mut output);
                    if data.flags & TF_ONE_WAY != 0 {
                        continue;
                    }
                    let reply = TransactionData {
                        target: data.target,
                        code: data.code,
                        sender_pid: 0,
                        ..Default::default()
                    };
                    writer.transaction(BR_REPLY, reply, &output[..written], &[])?;
                }
                Command::Fixed { command, .. } => {
                    // Looper and reference-count commands are acknowledged so
                    // a probing libbinder sees a live driver. `BC_REPLY` is a
                    // service-side command and is completed, not re-dispatched.
                    if matches!(command, BC_ENTER_LOOPER | BC_EXIT_LOOPER | BC_REPLY) {
                        writer.status(BR_NOOP)?;
                    } else {
                        writer.status(BR_NOOP)?;
                    }
                }
            }
        }
        Ok(writer.len())
    }
}

impl Default for Broker {
    fn default() -> Self {
        Self::new()
    }
}


/// Where the context-manager reply places its `flat_binder_object`, if any.
/// `None` means the reply has no object table (null binder or no binder).
fn reply_object_offset(code: u32, reply: &[u8]) -> Option<usize> {
    let at = match code {
        crate::aosp::GET_SERVICE | crate::aosp::CHECK_SERVICE => 4,
        crate::aosp::GET_SERVICE2 | crate::aosp::CHECK_SERVICE2 => 20,
        _ => return None,
    };
    let kind = u32::from_le_bytes(reply.get(at..at + 4)?.try_into().ok()?);
    matches!(
        kind,
        FLAT_TYPE_HANDLE
            | FLAT_TYPE_BINDER
            | FLAT_TYPE_WEAK_HANDLE
            | FLAT_TYPE_WEAK_BINDER
            | FLAT_TYPE_FD
    )
    .then_some(at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder_uapi::{BC_TRANSACTION, BR_REPLY, BR_TRANSACTION_COMPLETE};

    fn echo(cookie: u64, _code: u32, input: &[u8], output: &mut [u8]) -> usize {
        let _ = cookie;
        let len = input.len().min(output.len());
        output[..len].copy_from_slice(&input[..len]);
        len
    }

    fn transaction(handle: u32, code: u32, flags: u32, payload: &[u8]) -> [u8; 256] {
        let mut write = [0_u8; 256];
        write[0..4].copy_from_slice(&BC_TRANSACTION.to_le_bytes());
        let txn = TransactionData {
            target: u64::from(handle),
            code,
            flags,
            data_size: payload.len() as u64,
            ..Default::default()
        };
        write[4..68].copy_from_slice(&txn.encode());
        write[68..68 + payload.len()].copy_from_slice(payload);
        write
    }

    #[test]
    fn routes_a_transaction_and_builds_a_reply() {
        let mut broker = Broker::new();
        assert!(broker.register(5, 42, echo));
        let write = transaction(5, 9, 0, b"ping");
        let mut read = [0_u8; 256];
        let used = broker.write_read(&write[..68 + 4], &mut read).unwrap();
        assert_eq!(
            u32::from_le_bytes(read[0..4].try_into().unwrap()),
            BR_TRANSACTION_COMPLETE
        );
        assert_eq!(u32::from_le_bytes(read[4..8].try_into().unwrap()), BR_REPLY);
        let reply = TransactionData::decode(&read[8..72]).unwrap();
        assert_eq!(reply.code, 9);
        assert_eq!(&read[72..72 + 4], b"ping");
        assert_eq!(used, 76);
    }

    #[test]
    fn unknown_handle_is_a_dead_reply() {
        let mut broker = Broker::new();
        let write = transaction(77, 1, 0, b"");
        let mut read = [0_u8; 64];
        let used = broker.write_read(&write[..68], &mut read).unwrap();
        assert_eq!(
            u32::from_le_bytes(read[0..4].try_into().unwrap()),
            BR_TRANSACTION_COMPLETE
        );
        assert_eq!(
            u32::from_le_bytes(read[4..8].try_into().unwrap()),
            BR_DEAD_REPLY
        );
        assert_eq!(used, 8);
    }

    #[test]
    fn oneway_has_no_reply() {
        let mut broker = Broker::new();
        assert!(broker.register(1, 0, echo));
        let write = transaction(1, 3, TF_ONE_WAY, b"fire");
        let mut read = [0_u8; 64];
        let used = broker.write_read(&write[..68 + 4], &mut read).unwrap();
        assert_eq!(used, 4);
        assert_eq!(
            u32::from_le_bytes(read[0..4].try_into().unwrap()),
            BR_TRANSACTION_COMPLETE
        );
    }

    #[test]
    fn registration_rules() {
        let mut broker = Broker::new();
        assert!(!broker.register(0, 0, echo));
        assert!(broker.register(1, 0, echo));
        assert!(!broker.register(1, 0, echo));
        assert!(broker.is_registered(1));
        assert!(broker.unregister(1));
        assert!(!broker.unregister(1));
    }

    #[test]
    fn context_manager_returns_a_registered_service() {
        use crate::aosp::{Name, ParcelWriter, GET_SERVICE};
        let descriptor = Name::from_ascii(b"android.os.IServiceManager").unwrap();
        let service = Name::from_ascii(b"android.echo").unwrap();

        let mut payload = [0_u8; 160];
        let mut parcel = ParcelWriter::new(&mut payload);
        parcel.write_string16(&descriptor).unwrap();
        parcel.write_string16(&service).unwrap();
        let payload_len = parcel.len();

        let mut write = [0_u8; 256];
        write[0..4].copy_from_slice(&BC_TRANSACTION.to_le_bytes());
        let txn = TransactionData {
            target: 0,
            code: GET_SERVICE,
            data_size: payload_len as u64,
            ..Default::default()
        };
        write[4..68].copy_from_slice(&txn.encode());
        write[68..68 + payload_len].copy_from_slice(&payload[..payload_len]);

        let mut broker = Broker::new();
        assert!(broker.services.add(service, 9));

        let mut read = [0_u8; 256];
        broker
            .write_read(&write[..68 + payload_len], &mut read)
            .unwrap();
        assert_eq!(
            u32::from_le_bytes(read[0..4].try_into().unwrap()),
            BR_TRANSACTION_COMPLETE
        );
        assert_eq!(u32::from_le_bytes(read[4..8].try_into().unwrap()), BR_REPLY);
        let reply = TransactionData::decode(&read[8..72]).unwrap();
        assert_eq!(reply.code, GET_SERVICE);
        let parcel = &read[72..72 + reply.data_size as usize];
        // NO_EXCEPTION status, then a flat_binder_object of the UAPI handle
        // class, then the handle at object offset 8.
        assert_eq!(i32::from_le_bytes(parcel[0..4].try_into().unwrap()), 0);
        assert_eq!(
            u32::from_le_bytes(parcel[4..8].try_into().unwrap()),
            crate::binder_uapi::FLAT_TYPE_HANDLE
        );
        assert_eq!(
            u64::from_le_bytes(parcel[12..20].try_into().unwrap()),
            u64::from(9_u32)
        );
    }
}
