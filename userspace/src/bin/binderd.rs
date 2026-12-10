#![no_std]
#![no_main]

//! EL0 binder broker.
//!
//! Receives `BINDER_WRITE_READ` write buffers over framed IPC, runs them
//! through `android_proto::broker::Broker` (context manager included) and
//! returns the read buffer. The kernel never sees binder commands; a later
//! `/dev/binder` bridge only has to relay bytes to this service.
//!
//! Wire format: one `Kind::Binder` payload per request, containing exactly the
//! client's write buffer. The reply is a `Kind::Binder` payload with the
//! broker's read buffer (the client sizes its read buffer from the uapi).
//!
//! For now the broker also registers `android.echo` on handle 1, so a probe
//! can exercise `getService` and a transaction end to end without any HAL.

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

fn echo(_cookie: u64, _code: u32, input: &[u8], output: &mut [u8]) -> usize {
    let len = input.len().min(output.len());
    output[..len].copy_from_slice(&input[..len]);
    len
}

/// End-to-end context-manager check: a real uapi `BC_TRANSACTION` to handle 0
/// asking for `android.echo`, parsed back as a `BR_REPLY` with a handle.
fn selftest(broker: &mut Broker) -> bool {
    let descriptor = Name::from_ascii(b"android.os.IServiceManager").unwrap_or_else(|| {
        Name::from_units(&[b'a' as u16]).unwrap()
    });
    let service = Name::from_ascii(b"android.echo").unwrap_or_else(|| {
        Name::from_units(&[b'a' as u16]).unwrap()
    });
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
    if used < 80 {
        return false;
    }
    if u32::from_le_bytes(read[0..4].try_into().unwrap()) != BR_TRANSACTION_COMPLETE {
        return false;
    }
    if u32::from_le_bytes(read[4..8].try_into().unwrap()) != BR_REPLY {
        return false;
    }
    let Some(reply) = TransactionData::decode(&read[8..72]) else {
        return false;
    };
    let parcel = &read[72..72 + reply.data_size as usize];
    // flat_binder_object type 3 ("handle") with handle 1.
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

    let mut reassembler = Reassembler::new();
    loop {
        let mut message = ipc::Message::new(0, &[]);
        if !syscall::receive(&mut message) {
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
