#![no_std]
#![no_main]

//! Android personality init (skeleton).
//!
//! Registers itself with the native name server under
//! `android.servicemanager`, then runs the service registry. It is an ordinary
//! native EL0 task: no kernel code is Android-aware, and every Android
//! component above this point is a peer task talking framed IPC.

#[path = "../android/mod.rs"]
mod android;
#[path = "../ipc.rs"]
mod ipc;
#[path = "../syscall.rs"]
mod syscall;

use core::panic::PanicInfo;

#[no_mangle]
#[link_section = ".text._start"]
pub extern "C" fn _start(silverd_id: u64) -> ! {
    let mut attempts = 0;
    while !syscall::register(android::SERVICE_NAME) {
        attempts += 1;
        if attempts == 100 {
            syscall::klog(b"ANDROID: name server unavailable\r\n");
        }
        syscall::sleep(200);
    }
    if silverd_id != 0 {
        let ready = ipc::Message::new(0, b"ANDROID READY");
        let _ = syscall::send(silverd_id, &ready);
    }
    android::ServiceManager::new().run()
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {
        unsafe { core::arch::asm!("wfe", options(nomem, nostack)) };
    }
}
