use crate::console;
use crate::scheduler;

#[no_mangle]
pub extern "C" fn silver_handle_task_fault(esr: u64, elr: u64, far: u64) -> ! {
    // Reached from the EL0 sync vector with IRQs already masked and x0..x2
    // carrying ESR_EL1/ELR_EL1/FAR_EL1. console writes are raw MMIO pokes whose
    // TX wait restores the caller's DAIF, so they are safe in exception
    // context; nothing here may allocate or take a lock (the dying task may
    // still hold one). Format matches the other kernel dumps: fixed-width
    // uppercase hex, \r\n line ends.
    {
        let task_id = scheduler::current_task_id();
        console::write_str("Task ");
        console::write_dec_u64(task_id);
        console::write_str(" killed: Page Fault at 0x");
        console::write_hex_u64(far);
        console::write_str(" (ESR: 0x");
        console::write_hex_u64(esr);
        console::write_str(")\r\n");
        console::write_str("ELR_EL1=");
        console::write_hex_u64(elr);
        console::write_str("\r\n");
        // Fault forensics: the mmap region around FAR and the dying task's
        // last syscalls. Both are read-only ring/region walks, no allocation.
        scheduler::debug_fault_region(far as usize);
        #[cfg(feature = "linux-abi")]
        scheduler::debug_pc_region(elr as usize);
    }
    // The task touched something it must not (unmapped VA, privileged MSR,
    // EL1-only MMIO...). The kernel survives; the guilty task does not.
    // exit_current marks it Dead, hands back the console and schedules away;
    // reap_dead_tasks then releases its stack, TTBR0 tables and ELF image.
    scheduler::exit_current();
}
/// EL0 fault entry from the vector. Returns `0` when a write to a COW page was
/// repaired (the trampoline retries the instruction); any other fault falls
/// through to the normal task kill, which never returns.
pub const SYNTH_RING_LEN: usize = 32;
pub static SYNTH_RING_INDEX: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
#[no_mangle]
pub static mut SYNTH_RING: [[u64; 6]; SYNTH_RING_LEN] = [[0; 6]; SYNTH_RING_LEN];

pub const DUMP_RING_LEN: usize = 4;
pub const DUMP_LINE_MAX: usize = 2048;
pub static DUMP_RING_INDEX: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
pub static mut DUMP_RING_LENGTHS: [u32; DUMP_RING_LEN] = [0; DUMP_RING_LEN];
#[no_mangle]
pub static mut DUMP_RING: [u8; DUMP_RING_LEN * DUMP_LINE_MAX] = [0; DUMP_RING_LEN * DUMP_LINE_MAX];

pub const FAULT_RING_LEN: usize = 32;
pub static FAULT_RING_INDEX: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
#[no_mangle]
pub static mut FAULT_RING: [[u64; 6]; FAULT_RING_LEN] = [[0, 0, 0, 0, 0, 0]; FAULT_RING_LEN];

fn fault_ring_record(esr: u64, elr: u64, far: u64) {
    let index = FAULT_RING_INDEX.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let task = scheduler::current_task_id();
    // Region coverage of the faulting page in the thread-group owner's mmap
    // list (0 none, 1 non-lazy, 2 lazy, 3 lazy with zero prot), recorded at
    // fault entry so the ring shows context even after later faults wrap it.
    let coverage = scheduler::fault_coverage(far as usize);
    unsafe {
        let ring = core::ptr::addr_of_mut!(FAULT_RING);
        (*ring)[index % FAULT_RING_LEN] = [task, esr, elr, far, coverage.0, coverage.1];
    }
}

/// Walks the EL0 frame-pointer chain and prints each return address with its
/// library/offset. Called only on the final kill path, where the process can
/// no longer run a debuggerd.
#[cfg(feature = "linux-abi")]
pub(crate) fn dump_user_backtrace(frame: *const u64) {
    let mut fp = unsafe { *frame.add(29) };
    let mut pc = unsafe { *frame.add(30) };
    for depth in 0..16 {
        crate::console::write_str("  bt");
        crate::console::write_dec_u64(depth as u64);
        crate::console::write_str(" pc=0x");
        crate::console::write_hex_u64(pc);
        crate::scheduler::debug_pc_region(pc as usize);
        if fp == 0 || fp % 8 != 0 {
            break;
        }
        let mut pair = [0_u8; 16];
        if crate::user_memory::copy_from_user(fp, &mut pair).is_err() {
            break;
        }
        let next = u64::from_le_bytes(pair[..8].try_into().unwrap());
        let lr = u64::from_le_bytes(pair[8..].try_into().unwrap());
        if next <= fp {
            break;
        }
        fp = next;
        pc = lr;
    }
}

#[cfg(feature = "linux-abi")]
pub(crate) fn read_task_bytes(ttbr0: usize, mut address: u64, destination: &mut [u8]) -> bool {
    if ttbr0 == 0 {
        return false;
    }
    for byte in destination.iter_mut() {
        let Some(physical) = crate::mmu::user_physical_address(ttbr0, address as usize) else {
            return false;
        };
        *byte = unsafe { core::ptr::read_volatile(crate::memory::phys_to_virt(physical) as *const u8) };
        address = address.wrapping_add(1);
    }
    true
}

#[cfg(feature = "linux-abi")]
pub(crate) fn read_task_u32(ttbr0: usize, address: u64) -> Option<u32> {
    let mut bytes = [0_u8; 4];
    if read_task_bytes(ttbr0, address, &mut bytes) {
        Some(u32::from_le_bytes(bytes))
    } else {
        None
    }
}

#[cfg(feature = "linux-abi")]
pub(crate) fn dump_user_backtrace_task(tgid: u64, ttbr0: usize, frame: *const u64) {
    let mut fp = unsafe { *frame.add(29) };
    let mut pc = unsafe { *frame.add(30) };
    for depth in 0..48 {
        crate::console::write_str("  bt");
        crate::console::write_dec_u64(depth as u64);
        crate::console::write_str(" pc=0x");
        crate::console::write_hex_u64(pc);
        crate::scheduler::debug_pc_region_task(tgid, pc as usize);
        if fp == 0 || fp % 8 != 0 || (fp >> 48) != 0 {
            break;
        }
        let mut pair = [0_u8; 16];
        if !read_task_bytes(ttbr0, fp, &mut pair) {
            crate::console::write_str(" (fp unreadable)\r\n");
            break;
        }
        let next = u64::from_le_bytes(pair[..8].try_into().unwrap());
        let lr = u64::from_le_bytes(pair[8..].try_into().unwrap());
        if next <= fp || (next >> 48) != 0 || next % 8 != 0 {
            break;
        }
        fp = next;
        pc = lr;
    }
}

#[cfg(feature = "linux-abi")]
#[no_mangle]
pub extern "C" fn silver_handle_user_fault(_frame: *mut u64, esr: u64, elr: u64, far: u64) -> u64 {
    fault_ring_record(esr, elr, far);
    // TBI0 is on for user translations, so hardware ignored the top byte.
    // Software region lookups must see the same untagged address or a tagged
    // bionic/scudo pointer finds no mapping.
    let far = far & 0x00ff_ffff_ffff_ffff;
    // A CPU without Pointer Authentication (QEMU cortex-a72, early ARMv8)
    // traps the AAC instruction `RETAA`/`RETAB`. Android 16 userland is built
    // with `-mbranch-protection=standard`, so every signed return uses it.
    // Authenticating in software is not possible without the key registers;
    // the portable emulation is to treat a signed return as the plain `RET`
    // it wraps: branch to x30. The HINT-space PAC/AUT forms already execute
    // as NOP on such CPUs.
    if (esr >> 26) & 0x3f == 0 {
        let mut raw = [0_u8; 4];
        if crate::user_memory::copy_from_user(elr, &mut raw).is_ok() {
            let insn = u32::from_le_bytes(raw);
            if insn == 0xD65F_0BFF || insn == 0xD65F_0FFF {
                let x30 = unsafe { *_frame.add(30) };
                unsafe { *_frame.add(31) = x30; }
                return 0;
            }
            // Pointer-authentication register forms (XPACI/XPACD/PACIA*/
            // AUTIA*) live in the 0xDAC1 space and are UNDEFINED on a CPU
            // without ARMv8.3-PAuth — unlike the HINT-space PAC/AUT aliases,
            // which retire as NOP. Without the key registers the only
            // faithful software behaviour is to leave the value untouched,
            // which is exactly the point of a hint; skip the instruction.
            if insn & 0xffff_0000 == 0xdac1_0000 {
                unsafe { *_frame.add(31) = elr + 4; }
                return 0;
            }
            // Android's arm64 baseline includes ARMv8.1 LSE atomics. A CPU
            // without them traps here; the userland cannot run without
            // `ldapr`/`ldadd`/`swp`/`cas`, so execute them in software.
            // LSE atomics must be serialized across CPUs: the emulation is
            // a plain read-modify-write, so concurrent trapped atomics from
            // several vCPUs would race and corrupt userland locks/refcounts.
            {
                let _kernel_lock = crate::smp::BklGuard::new();
                if crate::lse::emulate(_frame, elr) {
                    crate::scheduler::note_lse_trap();
                    return 0;
                }
            }
        }
    }
    // Handled faults are silent by design; a page that is remapped without
    // dropping its fault condition would spin here forever. Log the first
    // handful and every 256th so such a loop is visible.
    #[cfg(feature = "bionic-probe")]
    {
        use core::sync::atomic::{AtomicUsize, Ordering};
        static FAULT_LOG: AtomicUsize = AtomicUsize::new(0);
        let n = FAULT_LOG.fetch_add(1, Ordering::Relaxed);
        if n < 12 || n % 256 == 0 {
            crate::console::write_str("UF task=");
            crate::console::write_dec_u64(crate::scheduler::current_task_id());
            crate::console::write_str(" n=");
            crate::console::write_dec_u64(n as u64);
            crate::console::write_str(" esr=0x");
            crate::console::write_hex_u64(esr);
            crate::console::write_str(" far=0x");
            crate::console::write_hex_u64(far);
            crate::console::write_str(" elr=0x");
            crate::console::write_hex_u64(elr);
            crate::console::write_str("\r\n");
            if n >= 12 && n % 256 == 0 {
                if (esr & (1 << 6)) != 0 {
                    crate::scheduler::log_fault_region(far as usize);
                }
            }
        }
    }
    #[cfg(feature = "gdb-stub")]
    if crate::debug::is_watchpoint(esr) {
        crate::debug::disarm();
        dump_user_frame(_frame, esr, elr, far);
        crate::gdb::serve(_frame, esr, elr, far);
        silver_handle_task_fault(esr, elr, far);
    }
    // Only a translation/permission abort can be repaired by paging one
    // page in. An "unknown reason" exception (EC=0) or any other class means
    // the task is corrupt; retrying it loops on the same instruction forever
    // and floods the console, so let the normal kill path take it.
    let class = (esr >> 26) & 0x3f;
    if class != 0x24 && class != 0x20 {
        dump_user_frame(_frame, esr, elr, far);
        dump_user_backtrace(_frame);
        silver_handle_task_fault(esr, elr, far);
    }
    // A fault that repeats at the same address is a handler bug or a PTE
    // that never becomes mapped. Do not spin: kill the task after a bounded
    // number of retries.
    {
        use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        static LAST_FAR: AtomicU64 = AtomicU64::new(u64::MAX);
        static REPEATS: AtomicUsize = AtomicUsize::new(0);
        let last = LAST_FAR.load(Ordering::Relaxed);
        if last == far {
            let repeats = REPEATS.fetch_add(1, Ordering::Relaxed) + 1;
            if repeats > 64 {
                dump_user_frame(_frame, esr, elr, far);
                silver_handle_task_fault(esr, elr, far);
            }
        } else {
            LAST_FAR.store(far, Ordering::Relaxed);
            REPEATS.store(0, Ordering::Relaxed);
        }
    }
    #[cfg(feature = "gdb-stub")]
    crate::debug::set_fault_context(far, elr);
    let recovered = {
        let _kernel_lock = crate::smp::BklGuard::new();
        let result = crate::scheduler::cow_fault(far as usize, esr);
        // esr=0x40 marks a kernel-initiated copy (back_user_pages): the
        // syscall wrote into a user buffer that is not backed. Record the
        // calling syscall and its buffer pointer - that identifies which
        // ioctl/read handed the kernel a bad address.
        if !result && esr == 0x40 {
            let index = SYNTH_RING_INDEX.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            unsafe {
                let frame = _frame;
                let x8 = *frame.add(8);
                let x0 = *frame.add(0);
                let x1 = *frame.add(1);
                let ring = core::ptr::addr_of_mut!(SYNTH_RING);
                (*ring)[index % SYNTH_RING_LEN] =
                    [scheduler::current_task_id(), x8, x0, x1, far, 0];
            }
        }
        result
    };
    #[cfg(feature = "gdb-stub")]
    crate::debug::clear_fault_context();
    #[cfg(feature = "gdb-stub")]
    if crate::debug::take_soft_hit() {
        crate::debug::disarm();
        dump_user_frame(_frame, esr, elr, far);
        crate::gdb::serve(_frame, esr, elr, far);
        silver_handle_task_fault(esr, elr, far);
    }
    if recovered {
        0
    } else {
        // Android's ART installs a SIGSEGV handler for implicit null checks
        // and for its fault manager. A fault that paging cannot repair must
        // become a signal, not an instant kill, or every Java-level null
        // check tears the runtime down.
        #[cfg(feature = "linux-abi")]
        if crate::scheduler::current_personality() == scheduler::Personality::Linux {
            let task = crate::scheduler::current_task_id();
            crate::linux_signal::raise(task, 11); // SIGSEGV
            let frame = unsafe {
                &mut *(_frame as *mut [u64; crate::syscall::FRAME_QUADWORDS])
            };
            // Translation faults are MAPERR; permission faults are ACCERR.
            // Address zero is special: the identity profile maps the kernel's
            // first gigabyte, so a null access faults with AP=EL1 (ACCERR)
            // instead of translation. Android's implicit-null-check handler
            // only recognises MAPERR, so report the null page that way.
            let code = if far < 0x1000 || (esr & 0x3f) < 0xd { 1_u32 } else { 2_u32 };
            // Record the faulting PC in the serial log: the mapping tells
            // which library/AOT image ran and at what file offset, which is
            // the difference between "a signal plumbing bug" and "this exact
            // instruction/field is uninitialised".
            crate::console::write_str("FAULTPC elr=0x");
            crate::console::write_hex_u64(elr);
            crate::console::write_str(" far=0x");
            crate::console::write_hex_u64(far);
            crate::console::write_str(" esr=0x");
            crate::console::write_hex_u64(esr);
            crate::console::write_str("\r\n");
            crate::scheduler::log_fault_region(elr as usize);
            crate::scheduler::debug_fault_region(far as usize);
            crate::scheduler::debug_lazy_fail(task, 4);
            {
                let f = _frame;
                let regs = unsafe { [*f.add(0), *f.add(1), *f.add(2), *f.add(3),
                                     *f.add(8), *f.add(29), *f.add(30)] };
                {
                    // ART keeps the Thread pointer and the GC marking
                    // register in callee-saved registers; printing them
                    // separates "app passed null" from "runtime register
                    // was never set up by our bare-metal entry".
                    crate::console::write_str("REGS2");
                    for index in 19..=28_u64 {
                        crate::console::write_str(" x");
                        crate::console::write_dec_u64(index);
                        crate::console::write_str("=");
                        crate::console::write_hex_u64(unsafe { *f.add(index as usize) });
                    }
                    crate::console::write_str("\r\n");
                }
                let tpidr: u64;
                unsafe { core::arch::asm!("mrs {}, tpidr_el0", out(reg) tpidr); }
                crate::console::write_str("REGS tid=");
                crate::console::write_dec_u64(crate::scheduler::current_task_id());
                crate::scheduler::debug_task_name();
                for (name, value) in [(" x0=", regs[0]), (" x1=", regs[1]), (" x2=", regs[2]),
                                      (" x3=", regs[3]), (" x8=", regs[4]), (" x29=", regs[5]),
                                      (" x30=", regs[6]), (" tpidr=", tpidr)] {
                    crate::console::write_str(name);
                    crate::console::write_hex_u64(value);
                }
                crate::console::write_str("\r\n");
            }
            dump_user_backtrace(_frame);
            crate::linux_signal::deliver_pending(frame, Some((far, code)));
            return 0;
        }
        dump_user_frame(_frame, esr, elr, far);
        dump_user_backtrace(_frame);
        #[cfg(feature = "gdb-stub")]
        crate::gdb::serve(_frame, esr, elr, far);
        silver_handle_task_fault(esr, elr, far)
    }
}

/// Without the Linux ABI there are no COW pages: any EL0 fault is final, but
/// the vector still references this symbol.
#[cfg(not(feature = "linux-abi"))]
#[no_mangle]
pub extern "C" fn silver_handle_user_fault(_frame: *mut u64, esr: u64, elr: u64, far: u64) -> u64 {
    silver_handle_task_fault(esr, elr, far)
}

/// Appends bytes to the fixed fault-report buffer.
fn push_bytes(line: &mut [u8], length: &mut usize, bytes: &[u8]) {
    let room = line.len().saturating_sub(*length);
    let take = bytes.len().min(room);
    line[*length..*length + take].copy_from_slice(&bytes[..take]);
    *length += take;
}

/// Appends a zero-padded 64-bit hex value (no `0x` prefix).
fn push_hex(line: &mut [u8], length: &mut usize, value: u64) {
    let mut digits = [b'0'; 16];
    for (digit, shift) in digits.iter_mut().zip((0..16).rev()) {
        let nibble = ((value >> (shift * 4)) & 0xF) as u8;
        *digit = if nibble < 10 {
            b'0' + nibble
        } else {
            b'a' + nibble - 10
        };
    }
    push_bytes(line, length, &digits);
}

/// Appends an unsigned decimal value.
fn push_number(line: &mut [u8], length: &mut usize, mut value: u64) {
    let mut digits = [0_u8; 20];
    let mut count = 0_usize;
    loop {
        digits[count] = b'0' + (value % 10) as u8;
        count += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    let mut reversed = [0_u8; 20];
    for index in 0..count {
        reversed[index] = digits[count - 1 - index];
    }
    push_bytes(line, length, &reversed[..count]);
}

/// Prints the saved EL0 register bank of the dying task.
///
/// The whole report is formatted into one buffer and published with a single
/// console write: two CPUs can fault at the same time, and a sequence of
/// small writes lets their registers interleave into a dump that then points
/// at the wrong task. The header repeats the task id, FAR, ELR and ESR so a
/// report can be attributed without relying on the adjacent "Task N killed"
/// line, which is a separate write.
fn dump_user_frame(frame: *mut u64, esr: u64, elr: u64, far: u64) {
    if frame.is_null() {
        return;
    }
    let names = [
        "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12", "x13",
        "x14", "x15", "x16", "x17", "x18", "x19", "x20", "x21", "x22", "x23", "x24", "x25", "x26",
        "x27", "x28", "x29", "x30",
    ];
    // Heap, not the 16 KiB kernel stack: the map/alias diagnostics below
    // call back into the allocator and scheduler while this buffer is live.
    let mut line = alloc::vec![0_u8; 4096];
    let mut length = 0_usize;

    push_bytes(&mut line[..], &mut length, b"FAULT task=");
    push_number(&mut line, &mut length, crate::scheduler::current_task_id());
    push_bytes(&mut line[..], &mut length, b" esr=0x");
    push_hex(&mut line[..], &mut length, esr);
    push_bytes(&mut line[..], &mut length, b" far=0x");
    push_hex(&mut line[..], &mut length, far);
    push_bytes(&mut line[..], &mut length, b" elr=0x");
    push_hex(&mut line[..], &mut length, elr);
    // Identify the program: which binary faulted (busybox applet, openrc,
    // phoc, ...) decides the whole investigation path.
    push_bytes(&mut line[..], &mut length, b" argv=");
    let mut argv = [0_u8; 96];
    let argv_length = crate::scheduler::current_task_argv_prefix(&mut argv);
    push_bytes(&mut line[..], &mut length, &argv[..argv_length]);
    push_bytes(&mut line[..], &mut length, b"\r\n");
    for (index, name) in names.iter().enumerate() {
        push_bytes(&mut line[..], &mut length, name.as_bytes());
        push_bytes(&mut line[..], &mut length, b"=0x");
        push_hex(&mut line[..], &mut length, unsafe { *frame.add(index) });
        push_bytes(
            &mut line,
            &mut length,
            if index % 4 == 3 { b"\r\n" } else { b" " },
        );
    }
    let sp: u64;
    unsafe {
        core::arch::asm!("mrs {}, sp_el0", out(reg) sp);
    }
    push_bytes(&mut line[..], &mut length, b"SP_EL0=0x");
    push_hex(&mut line[..], &mut length, sp);
    {
        let mut diag = [0_u8; 160];
        let diag_length = crate::scheduler::cow_diagnostic(far as usize, &mut diag);
        push_bytes(&mut line[..], &mut length, &diag[..diag_length]);
        push_bytes(&mut line[..], &mut length, b"\r\n");
    }
    // Hex-dump the memory around x19 (frame[19]): for corrupted-object faults
    // the shape of the neighborhood (pointer-like? protocol bytes?) says
    // whether a wild kernel copy or an object overwrite is the culprit. The
    // read is fault-safe and skips silently when x19 is not user memory.
    {
        const DUMP_RANGE: i64 = 96;
        let x19 = unsafe { *frame.add(19) };
        let start = x19.saturating_sub(DUMP_RANGE as u64) & !0x7;
        let mut dump = [0_u8; 2 * DUMP_RANGE as usize];
        // Only probe plausibly-user pointers: a kernel VA here (a wild
        // register at fault time) must not drive any page-table walk.
        if start < (1_u64 << 48) && crate::user_memory::copy_from_user(start, &mut dump).is_ok() {
            push_bytes(&mut line[..], &mut length, b"MEM x19-96:\r\n");
            for word in dump.chunks_exact(8) {
                push_bytes(&mut line[..], &mut length, b"  0x");
                push_hex(
                    &mut line,
                    &mut length,
                    start + (word.as_ptr() as usize - dump.as_ptr() as usize) as u64,
                );
                push_bytes(&mut line[..], &mut length, b"=0x");
                push_hex(
                    &mut line,
                    &mut length,
                    u64::from_le_bytes(word.try_into().unwrap()),
                );
                push_bytes(&mut line[..], &mut length, b"\r\n");
            }
        }
    }
    // The instruction bytes at ELR-16, read from the faulting task's own
    // address space: they identify the code that actually faulted without
    // trusting any symbol/base assumptions.
    {
        let mut code = [0_u8; 16];
        let base = elr.saturating_sub(16) & !0x3;
        if crate::user_memory::copy_from_user(base, &mut code).is_ok() {
            push_bytes(&mut line[..], &mut length, b"CODE elr-16=0x");
            push_hex(&mut line[..], &mut length, base);
            push_bytes(&mut line[..], &mut length, b":");
            for word in code.chunks_exact(4) {
                let insn = u32::from_le_bytes(word.try_into().unwrap());
                push_bytes(&mut line[..], &mut length, b" ");
                let mut digits = [0_u8; 8];
                for (index, byte) in digits.iter_mut().enumerate() {
                    let nibble = ((insn >> (28 - 4 * index)) & 0xF) as u8;
                    *byte = if nibble < 10 {
                        b'0' + nibble
                    } else {
                        b'a' + nibble - 10
                    };
                }
                push_bytes(&mut line[..], &mut length, &digits);
            }
            push_bytes(&mut line[..], &mut length, b"\r\n");
        }
    }
    // Physical backing of the faulting page and of x19's page: if far's
    // frame is owned by another region somewhere, the alias report and this
    // line together nail the corruption down.
    let ttbr0 = crate::scheduler::current_task_ttbr0();
    for (label, address) in [("far", far), ("x19", unsafe { *frame.add(19) })] {
        if let Some(physical) = crate::mmu::user_physical_address(ttbr0, address as usize & !0xFFF)
        {
            push_bytes(&mut line[..], &mut length, b"PHYS ");
            push_bytes(&mut line[..], &mut length, label.as_bytes());
            push_bytes(&mut line[..], &mut length, b" page=0x");
            push_hex(&mut line[..], &mut length, physical as u64 & !0xFFF);
            push_bytes(&mut line[..], &mut length, b"\r\n");
        }
    }
    console::write_bytes(&line[..length]);
    // The full report also lands in a static ring: console writes drop under
    // load, and the QEMU monitor pmemsave path reads this reliably. Four
    // slots, each holding one complete dump line.
    DUMP_RING_INDEX.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    {
        let slot =
            (DUMP_RING_INDEX.load(core::sync::atomic::Ordering::Relaxed) - 1) % DUMP_RING_LEN;
        let take = length.min(DUMP_LINE_MAX);
        unsafe {
            let base = core::ptr::addr_of_mut!(DUMP_RING) as *mut u8;
            let destination = base.add(slot * DUMP_LINE_MAX);
            core::ptr::copy_nonoverlapping(line.as_ptr(), destination, take);
            let lengths = core::ptr::addr_of_mut!(DUMP_RING_LENGTHS) as *mut u32;
            *lengths.add(slot) = take as u32;
        }
    }
    // The virtual map decides whether the corruption is a VA collision: two
    // lines sharing an address range are the smoking gun.
    crate::scheduler::dump_current_task_map();
    crate::scheduler::dump_physical_alias_report();
}

#[no_mangle]
pub extern "C" fn silver_handle_exception(kind: u64, esr: u64, elr: u64, far: u64) -> ! {
    // EL1 / kernel path: a fault from EL1 (or a boot/allocator/IRQ failure
    // reported through a synthetic kind) cannot be resumed without risking
    // kernel state. The panic module owns the banner, the code mapping, the
    // ramoops record and the final wfe loop.
    let (code, name) = crate::panic::code_for_kind(kind);
    crate::panic::halt(code, name, esr, elr, far)
}
