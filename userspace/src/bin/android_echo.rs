#![no_std]
#![no_main]

//! Minimal Android-personality service used by the phase-1 smoke test.
//!
//! Registers as `android.echo` and answers two transaction codes:
//! - `1` echoes the request body,
//! - `2` returns `pong`.
//!
//! It proves that a transaction addressed to a handle is relayed through the
//! service manager with the correct caller identity.

#[path = "../android/mod.rs"]
mod android;
#[path = "../ipc.rs"]
mod ipc;
#[path = "../syscall.rs"]
mod syscall;

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU32, Ordering};

const CODE_ECHO: u32 = 1;
const CODE_PING: u32 = 2;
const CODE_CHECKSUM: u32 = 3;
const CODE_CAP: u32 = 4;
const CODE_COUNT: u32 = 5;
const CODE_ONEWAY: u32 = 100;

static ONEWAY_COUNT: AtomicU32 = AtomicU32::new(0);

struct Echo;

impl Echo {
    fn checksum(data: &[u8]) -> u32 {
        let mut hash: u32 = 0x811c_9dc5;
        for &byte in data {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
        hash
    }
}

impl android::Handler for Echo {
    fn transact(&mut self, code: u32, data: &[u8], out: &mut [u8]) -> usize {
        match code {
            CODE_ECHO => {
                let len = data.len().min(out.len());
                out[..len].copy_from_slice(&data[..len]);
                len
            }
            CODE_PING => {
                out[..4].copy_from_slice(b"pong");
                4
            }
            _ => 0,
        }
    }

    fn transact_shared(&mut self, code: u32, data: &[u8], out: &mut [u8]) -> usize {
        match code {
            CODE_CHECKSUM => {
                out[..4].copy_from_slice(&Self::checksum(data).to_le_bytes());
                4
            }
            _ => self.transact(code, data, out),
        }
    }

    fn transact_binder(
        &mut self,
        header: &android_proto::binder::TxHeader,
        data: &[u8],
        out: &mut [u8],
    ) -> usize {
        if header.oneway() {
            if header.code == CODE_ONEWAY {
                ONEWAY_COUNT.fetch_add(1, Ordering::Relaxed);
            }
            return 0;
        }
        let reply = android_proto::binder::TxHeader {
            command: android_proto::binder::BR_REPLY,
            code: header.code,
            flags: 0,
            sender_pid: 0,
            data_size: 0,
            offsets: 0,
        };
        if header.code == CODE_COUNT {
            return android_proto::binder::encode(
                reply,
                &ONEWAY_COUNT.load(Ordering::Relaxed).to_le_bytes(),
                &[],
                out,
            )
            .unwrap_or(0);
        }
        android_proto::binder::encode(reply, data, &[], out).unwrap_or(0)
    }

    fn transact_handle(
        &mut self,
        code: u32,
        cap: u64,
        rights: u32,
        data: &[u8],
        out: &mut [u8],
    ) -> usize {
        match code {
            // Debug: id, resolved target, and the rights mask that matched.
            CODE_CAP => {
                let target = syscall::cap_get_task_id(cap).unwrap_or(0);
                android_proto::put_u32(out, cap as u32);
                android_proto::put_u64(&mut out[4..], target);
                android_proto::put_u32(&mut out[12..], rights);
                16
            }
            _ => self.transact(code, data, out),
        }
    }
}

#[no_mangle]
#[link_section = ".text._start"]
pub extern "C" fn _start(silverd_id: u64) -> ! {
    let mut client = loop {
        match android::Client::connect() {
            Some(client) => break client,
            None => syscall::sleep(200),
        }
    };
    while client.register("android.echo").is_none() {
        syscall::sleep(200);
    }
    if silverd_id != 0 {
        let ready = ipc::Message::new(0, b"ECHO READY");
        let _ = syscall::send(silverd_id, &ready);
    }
    android::Server::new().run(&mut Echo)
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {
        unsafe { core::arch::asm!("wfe", options(nomem, nostack)) };
    }
}
