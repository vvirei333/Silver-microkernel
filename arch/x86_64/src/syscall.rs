//! Ring3 entry (`enter_ring3` via iretq, argument in rdi) and the kernel
//! syscall dispatcher for both personalities: native Silver numbers and
//! the lean Linux x86_64 shim. Split out of `main.rs` (see
//! `docs/ARCH_MAP.md`); target home `kernel/bsd/linux_abi` (Linux side)
//! plus the native dispatch in `kernel/mach/syscall.rs` once the shared
//! kernel binary exists.

use crate::interrupts::{
    GDT, LINUX_PERSONALITY, TSS, UCODE_R3, UDATA_R3, halt_forever, install_user_tables, rdmsr,
    wrmsr,
};
use crate::serial::{putc, write_hex, write_str, write_u64};
use crate::{LINUX_BRK_CUR, LINUX_MMAP_CUR, LINUX_WINDOW_END, getc};
use crate::serial;

extern "C" {
}

/// Enter ring3 at `entry` via `iretq`, with `arg` in `rdi` (the Silver
/// userspace `_start(argument)` convention). Never returns.
pub(crate) fn enter_ring3(entry: u64, arg: u64, linux_personality: bool, stack_override: u64) -> ! {
    install_user_tables();
    unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_PERSONALITY), linux_personality) };
    unsafe {
        write_str("tss rsp0=");
        write_hex(core::ptr::read((core::ptr::addr_of!(TSS) as *const u8).add(4) as *const u64));
        write_str(" gdt5=");
        write_hex(core::ptr::read((core::ptr::addr_of!(GDT) as *const u64).add(5)));
        write_str(" gdt6=");
        write_hex(core::ptr::read((core::ptr::addr_of!(GDT) as *const u64).add(6)));
        write_str("\r\n");
    }
    write_str("entering ring3 (iretq)...\r\n");
    let stack = if stack_override != 0 {
        stack_override
    } else {
        crate::USER_STACK_TOP
    };
    write_str("ring3 frame rip=");
    write_hex(entry);
    write_str(" rsp=");
    write_hex(stack);
    write_str(" cs=");
    write_hex(UCODE_R3);
    write_str(" ss=");
    write_hex(UDATA_R3);
    write_str("\r\n");
    unsafe {
        core::arch::asm!(
            "push {ss}",
            "push {rsp}",
            "push {flags}",
            "push {cs}",
            "push {rip}",
            "mov {arg}, rdi",
            "iretq",
            ss = in(reg) UDATA_R3,
            rsp = in(reg) stack,
            // IF=1, bit 1 set. IOPL remains zero: ring3 cannot execute port
            // I/O directly and must use the syscall console interface.
            flags = in(reg) 0x0202u64,
            cs = in(reg) UCODE_R3,
            rip = in(reg) entry,
            arg = in(reg) arg,
            options(nostack, noreturn),
        );
    }
}

/// Kernel side of the Silver syscall ABI on x86_64 (native numbers plus
/// the Linux personality shim). Called from the `syscall` entry stub.
#[no_mangle]
pub extern "C" fn syscall_dispatch(number: u64, a0: u64, a1: u64, a2: u64, _a3: u64) -> u64 {
    // Linux x86_64 personality (the same idea as the AArch64 `linux_abi`
    // module, kept deliberately tiny here): only the numbers a first
    // Linux ELF needs. fd=1 write and exit; everything else fails closed
    // until the ported fd/VFS layer lands.
    let linux = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_PERSONALITY)) };
    if linux {
        return match number {
            1 => {
                // write(fd=a0, buf=a1, len=a2); stdout/stderr both go to
                // the console at this stage (glibc fatal diagnostics use fd 2).
                if (a0 != 1 && a0 != 2) || a1 == 0 || a2 > 256 {
                    return u64::MAX;
                }
                for i in 0..a2 as usize {
                    putc(unsafe { core::ptr::read_volatile((a1 as *const u8).add(i)) });
                }
                a2
            }
            20 => {
                // writev(fd=a0, iov=a1, iovcnt=a2): iovec pairs (ptr,len).
                if (a0 != 1 && a0 != 2) || a1 == 0 || a2 > 16 {
                    return u64::MAX;
                }
                let mut total = 0u64;
                for i in 0..a2 as usize {
                    let base = unsafe { (a1 as *const u8).add(i * 16) };
                    let ptr = unsafe { core::ptr::read_volatile(base as *const u64) };
                    let len = unsafe { core::ptr::read_volatile(base.add(8) as *const u64) };
                    if ptr == 0 || len > 4096 {
                        return u64::MAX;
                    }
                    for j in 0..len as usize {
                        putc(unsafe { core::ptr::read_volatile((ptr as *const u8).add(j)) });
                    }
                    total += len;
                }
                total
            }
            0 => {
                // read(fd=0, buf=a1, len=a2) from the COM1 console.
                if a0 != 0 || a1 == 0 || a2 > 256 {
                    return u64::MAX;
                }
                for i in 0..a2 as usize {
                    let byte = getc();
                    unsafe { core::ptr::write_volatile((a1 as *mut u8).add(i), byte) };
                }
                a2
            }
            63 => {
                // uname(struct utsname *a1): six 65-byte fields. The
                // values mirror the AArch64 Linux personality identity.
                if a1 == 0 {
                    return u64::MAX;
                }
                let mut uts = [0u8; 390];
                let fields: [(usize, &[u8]); 4] = [
                    (0, b"Linux"),
                    (65, b"silver-pc"),
                    (130, b"6.6.0-silver"),
                    (260, b"x86_64"),
                ];
                for (off, text) in fields {
                    uts[off..off + text.len()].copy_from_slice(text);
                }
                for (i, &b) in uts.iter().enumerate() {
                    unsafe { core::ptr::write_volatile((a1 as *mut u8).add(i), b) };
                }
                0
            }
            158 => {
                // arch_prctl: FS base is the one glibc TLS cannot live
                // without — write the MSR directly (stage: no GS either).
                match a0 {
                    0x1002 => {
                        wrmsr(0xC000_0101, a1);
                        0
                    }
                    0x1003 => {
                        if a1 == 0 {
                            return u64::MAX;
                        }
                        let fs_base = rdmsr(0xC000_0101);
                        unsafe { core::ptr::write_volatile(a1 as *mut u64, fs_base) };
                        0
                    }
                    _ => u64::MAX,
                }
            }
            10 => 0, // mprotect: current early mappings are permissive 2 MiB pages.
            21 => (-2i64) as u64, // access: rootfs pathname VFS is not connected yet.
            24 => 0, // sched_yield: single runnable task.
            39 => 1, // getpid
            102 => 0, // getuid
            104 => 0, // getgid
            107 => 0, // geteuid
            108 => 0, // getegid
            186 => 1, // gettid
            201 => 0, // time: epoch unavailable in this boot slice.
            202 => 0, // futex: one task; no wait queue yet.
            273 | 302 | 334 => 0,
            218 => 0, // set_tid_address
            60 | 231 => {
                write_str("[linux] exit status=");
                write_u64(a0);
                write_str("\r\n");
                halt_forever()
            }
            9 => {
                // mmap(addr=a0 hint ignored, len=a1, prot, flags, fd, off):
                // bump-allocate inside the loaded image window. The stage
                // loader maps one 2 MiB window, so that is the arena.
                let len = (a1 + 0xFFF) & !0xFFF;
                let cur = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_MMAP_CUR)) };
                let end = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_WINDOW_END)) };
                if a1 == 0 || cur + len > end || cur == 0 {
                    return u64::MAX;
                }
                // Linux guarantees zero-filled fresh mappings; the pool
                // arena holds stale ELF bytes until we clear them.
                unsafe {
                    core::ptr::write_bytes(cur as *mut u8, 0, len as usize);
                    core::ptr::write(core::ptr::addr_of_mut!(LINUX_MMAP_CUR), cur + len);
                }
                cur
            }
            // These operations are not implemented by this experimental
            // single-task loader. Fail closed rather than report success.
            12 => {
                // brk(addr=a0): 0 queries; shrinking/growing inside the
                // window just moves the break (pages already present).
                let cur = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_BRK_CUR)) };
                let end = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_WINDOW_END)) };
                if a0 != 0 && a0 >= cur.saturating_sub(0x1000_0000) && a0 < end {
                    if a0 > cur {
                        unsafe { core::ptr::write_bytes(cur as *mut u8, 0, (a0 - cur) as usize) };
                    }
                    unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_BRK_CUR), a0) };
                    a0
                } else {
                    cur
                }
            }
            _ => {
                write_str("[linux] unsupported syscall=");
                write_u64(number);
                write_str("\r\n");
                (-38i64) as u64
            }, // -ENOSYS: unknown Linux ABI number
        };
    }
    match number {
        6 => {
            write_str("[syscall] n=6");
            let len = a1 as usize;
            if a0 == 0 || len > 256 {
                return u64::MAX;
            }
            let mut buf = [0_u8; 256];
            for i in 0..len {
                buf[i] = unsafe { core::ptr::read_volatile((a0 as *const u8).add(i)) };
            }
            for &b in &buf[..len] {
                putc(b);
            }
            write_str("[syscall] print done len=");
            write_u64(len as u64);
            write_str("\r\n");
            len as u64
        }
        7 => 42,
        19 => {
            // Native userspace console input: one non-blocking byte. The
            // userspace UART service uses this instead of port I/O.
            match serial::poll_serial().or_else(crate::interrupts::kbd_pop) {
                Some(byte) => byte as u64,
                None => u64::MAX,
            }
        }
        1 => {
            write_str("[syscall] ring3 exit requested\r\n");
            0
        }
        15 => {
            write_str("[syscall] ring3 SYS_EXIT status=");
            write_u64(a0);
            write_str(" (stage5: halting; no scheduler yet)\r\n");
            halt_forever()
        }
        111 => {
            // SYS_UART_INFO: 0=base 1=size 2=irq 3=kind (3 = NS16550).
            match a0 {
                0 => 0x3F8,
                1 => 8,
                2 => 4,
                3 => 3,
                _ => u64::MAX,
            }
        }
        // Quiet polling-path syscalls Howler spins on; real semantics land
        // with the scheduler (stage 6): receive times out, wait_irq
        // returns immediately (busy poll), try_send fails (no tasks yet),
        // stop_console is a no-op without a console owner.
        3 => u64::MAX - 1, // SYS_RECEIVE timeout sentinel
        64 => 0,          // SYS_WAIT_IRQ
        65 => u64::MAX,   // SYS_TRY_SEND
        66 => 0,          // SYS_STOP_CONSOLE
        _ => {
            write_str("[syscall] n=");
            write_u64(number);
            write_str(" unknown\r\n");
            u64::MAX
        }
    }
}
