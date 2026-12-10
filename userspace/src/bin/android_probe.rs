#![no_std]
#![no_main]

//! Phase-1 smoke test for the Android personality.
//!
//! Waits for the manager and `android.echo`, then runs two transactions:
//! a short ping and a 40-byte echo (three protocol frames, so chunking and
//! reassembly are exercised end to end). Prints PASS or FAIL once and parks.

#[path = "../android/mod.rs"]
mod android;
#[path = "../ipc.rs"]
mod ipc;
#[path = "../syscall.rs"]
mod syscall;

use core::panic::PanicInfo;

const CODE_ECHO: u32 = 1;
const CODE_PING: u32 = 2;
const CODE_CHECKSUM: u32 = 3;
const CODE_CAP: u32 = 4;
const SHARED_LEN: usize = 4096;
const ECHO_BODY: &[u8] = b"silver-android-personality-phase-one!!";

fn pattern(index: usize) -> u8 {
    (index % 251) as u8
}

#[no_mangle]
#[link_section = ".text._start"]
pub extern "C" fn _start(_silverd_id: u64) -> ! {
    record(b"probe: start\n");
    let mut client = loop {
        match android::Client::connect() {
            Some(client) => break client,
            None => syscall::sleep(200),
        }
    };
    record(b"probe: manager found\n");

    let mut echo = None;
    for _ in 0..40 {
        if let Some(found) = client.lookup("android.echo") {
            echo = Some(found);
            break;
        }
        syscall::sleep(250);
    }
    let Some((_echo_task, handle)) = echo else {
        record(b"probe: echo missing\n");
        record(b"ANDROID: SMOKE FAIL\n");
        loop {
            syscall::sleep(60_000);
        }
    };
    record(b"probe: echo found\n");

    // Phase 2/4: the manager's heap owns the DMA run. We receive a lease,
    // map it read/write, and the manager re-leases the same range to the
    // service when the shared transaction is forwarded.
    let shared_ok = match client.alloc_buffer(SHARED_LEN as u32) {
        Some((paddr, length)) => match syscall::map_phys(paddr, length as u64) {
            Some(vaddr) => {
                let base = vaddr as *mut u8;
                for index in 0..SHARED_LEN {
                    unsafe { base.add(index).write(pattern(index)) };
                }
                let mut expected: u32 = 0x811c_9dc5;
                for index in 0..SHARED_LEN {
                    expected ^= u32::from(pattern(index));
                    expected = expected.wrapping_mul(0x0100_0193);
                }
                let answered =
                    match client.transact_shared(handle, CODE_CHECKSUM, paddr, length) {
                        Some((android_proto::Kind::Reply, reply)) => {
                            reply == &expected.to_le_bytes()[..]
                        }
                        _ => false,
                    };
                let _ = syscall::munmap(vaddr as usize, length as usize);
                if answered {
                    record(b"probe: shared ok\n");
                    syscall::print("P2 SHARED OK\r\n");
                } else {
                    record(b"probe: shared failed\n");
                    syscall::print("P2 SHARED FAIL\r\n");
                }
                answered
            }
            None => {
                record(b"probe: map failed\n");
                syscall::print("P2 MAP FAIL\r\n");
                false
            }
        },
        None => {
            record(b"probe: no heap\n");
            syscall::print("P2 HEAP FAIL\r\n");
            false
        }
    };

    // Phase 3: the manager leased the same range to the service, so the
    // service holds a capability targeting the manager. The probe resolves
    // it positively and must be refused for a right never delegated.
    let owner = client.server_id();
    let cap_ok = {
        let positive = match client.transact_handle(
            handle,
            CODE_CAP,
            owner,
            syscall::CAP_DMA_SHARE,
            b"",
        ) {
            Some((android_proto::Kind::Reply, reply)) if reply.len() >= 16 => {
                let cap = u32::from_le_bytes([reply[0], reply[1], reply[2], reply[3]]);
                let target = u64::from_le_bytes([
                    reply[4], reply[5], reply[6], reply[7], reply[8], reply[9], reply[10],
                    reply[11],
                ]);
                syscall::print("P3 pos: cap=");
                syscall::print_dec_u64(cap as u64);
                syscall::print(" target=");
                syscall::print_dec_u64(target);
                syscall::print(" owner=");
                syscall::print_dec_u64(owner);
                syscall::print("\r\n");
                cap != 0 && target == owner
            }
            _ => false,
        };
        let negative = match client.transact_handle(
            handle,
            CODE_CAP,
            owner,
            syscall::CAP_IRQ,
            b"",
        ) {
            Some((android_proto::Kind::Error, _)) => {
                syscall::print("P3 neg: EPERM\r\n");
                true
            }
            Some(_) => {
                syscall::print("P3 neg: unexpected\r\n");
                false
            }
            None => {
                syscall::print("P3 neg: timeout\r\n");
                false
            }
        };
        if positive && negative {
            record(b"probe: cap ok\n");
            syscall::print("P3 CAP OK\r\n");
        } else {
            record(b"probe: cap failed\n");
            syscall::print("P3 CAP FAIL\r\n");
        }
        positive && negative
    };

    // Phase 5: carry a binder-lite message over the real framed transport.
    let binder_ok = {
        use android_proto::binder;
        let header = binder::TxHeader {
            command: binder::BC_TRANSACTION,
            code: 0x1234,
            flags: 0,
            sender_pid: 0,
            data_size: 0,
            offsets: 0,
        };
        let mut message = [0_u8; 64];
        let len = binder::encode(header, b"binder-lite", &[], &mut message).unwrap_or(0);
        let ok = match client.binder_transact(handle, &message[..len]) {
            Some((android_proto::Kind::Binder, reply)) => {
                match binder::TxHeader::decode(reply) {
                    Ok(parsed)
                        if parsed.command == binder::BR_REPLY
                            && parsed.code == 0x1234
                            && parsed.data_size as usize <= reply.len() - binder::HEADER_LEN =>
                    {
                        &reply[binder::HEADER_LEN..binder::HEADER_LEN + parsed.data_size as usize]
                            == b"binder-lite"
                    }
                    _ => false,
                }
            }
            _ => false,
        };
        if ok {
            record(b"probe: binder ok\n");
            syscall::print("P5 BINDER OK\r\n");
        } else {
            record(b"probe: binder failed\n");
            syscall::print("P5 BINDER FAIL\r\n");
        }
        ok
    };

    // Oneway delivery + BR_REPLY counter query.
    let oneway_ok = {
        use android_proto::binder;
        let header = binder::TxHeader {
            command: binder::BC_TRANSACTION,
            code: 100,
            flags: binder::TF_ONE_WAY,
            sender_pid: 0,
            data_size: 0,
            offsets: 0,
        };
        let mut message = [0_u8; 64];
        let len = binder::encode(header, b"", &[], &mut message).unwrap_or(0);
        let sent = client.binder_transact_oneway(handle, &message[..len]);
        let query = binder::TxHeader {
            command: binder::BC_TRANSACTION,
            code: 5,
            flags: 0,
            sender_pid: 0,
            data_size: 0,
            offsets: 0,
        };
        let qlen = binder::encode(query, b"", &[], &mut message).unwrap_or(0);
        let mut count: u64 = u64::MAX;
        let counted = match client.binder_transact(handle, &message[..qlen]) {
            Some((android_proto::Kind::Binder, reply)) => match binder::TxHeader::decode(reply) {
                Ok(parsed) if parsed.data_size == 4 => {
                    count = u32::from_le_bytes([
                        reply[binder::HEADER_LEN],
                        reply[binder::HEADER_LEN + 1],
                        reply[binder::HEADER_LEN + 2],
                        reply[binder::HEADER_LEN + 3],
                    ]) as u64;
                    count >= 1
                }
                _ => false,
            },
            _ => false,
        };
        syscall::print("P5 oneway sent=");
        syscall::print_dec_u64(u64::from(sent));
        syscall::print(" count=");
        syscall::print_dec_u64(count);
        syscall::print("\r\n");
        if sent && counted {
            record(b"probe: oneway ok\n");
            syscall::print("P5 ONEWAY OK\r\n");
        } else {
            record(b"probe: oneway failed\n");
            syscall::print("P5 ONEWAY FAIL\r\n");
        }
        sent && counted
    };

    let mut passed = false;
    for _ in 0..40 {
        let ping_ok = match client.transact(handle, CODE_PING, b"") {
            Some((android_proto::Kind::Reply, reply)) => reply == b"pong",
            _ => false,
        };
        let echo_ok = {
            let result = client.transact(handle, CODE_ECHO, ECHO_BODY);
            match result {
                Some((android_proto::Kind::Reply, reply)) => reply == ECHO_BODY,
                _ => false,
            }
        };
        if shared_ok && cap_ok && binder_ok && oneway_ok && ping_ok && echo_ok {
            passed = true;
            break;
        }
        syscall::sleep(250);
    }

    let result: &[u8] = if passed {
        b"ANDROID: SMOKE PASS\n"
    } else {
        b"ANDROID: SMOKE FAIL\n"
    };
    // Background console output is discarded once Howl owns the console, so
    // the result is also recorded on SFS where the shell can read it.
    record(result);
    syscall::print(core::str::from_utf8(result).unwrap_or("ANDROID: SMOKE ?\n"));

    loop {
        syscall::sleep(60_000);
    }
}

fn record(bytes: &[u8]) {
    // Mirror every record to the unconditional diagnostic console so the smoke
    // test is observable even when a foreground shell owns the terminal.
    syscall::klog(bytes);
    const PATH: &str = "/sfs/android-smoke";
    let _ = syscall::fs_create(PATH);
    let flags = syscall::OPEN_WRITE | syscall::OPEN_APPEND;
    if let Some(fd) = syscall::fs_open(PATH, flags) {
        let _ = syscall::fs_write(fd, bytes);
        let _ = syscall::fs_close(fd);
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {
        unsafe { core::arch::asm!("wfe", options(nomem, nostack)) };
    }
}
