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

use android_proto::aosp::{Name, ParcelWriter, GET_SERVICE};
use android_proto::binder_uapi::{
    TransactionData, BC_TRANSACTION, BR_REPLY, BR_TRANSACTION_COMPLETE,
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
    const MAX_PENDING: usize = 16;
    let mut pending: [(u64, u64); MAX_PENDING] = [(0, 0); MAX_PENDING];
    loop {
        if port_attached {
            let mut sender = 0_u64;
            if let Some((seq, length)) = syscall::port_fetch_id(&mut port_request, &mut sender) {
                if length == 0 {
                    if let Some(slot) = pending
                        .iter_mut()
                        .find(|slot| slot.0 == sender || slot.0 == 0)
                    {
                        *slot = (sender, seq);
                    }
                    continue;
                }
                // A non-empty write means the task is active again; any parked
                // read of its own is stale.
                for slot in pending.iter_mut() {
                    if slot.0 == sender {
                        *slot = (0, 0);
                    }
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
