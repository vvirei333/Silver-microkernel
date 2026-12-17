#![cfg_attr(not(feature = "std"), no_std)]
#![cfg_attr(not(feature = "std"), no_main)]

#[cfg(not(feature = "std"))]
extern crate alloc;

#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/allocator.rs"]
mod allocator;
#[cfg(not(feature = "std"))]
#[path = "../kernel/bsd/block.rs"]
mod block;
#[cfg(not(feature = "std"))]
#[path = "../kernel/boot/mod.rs"]
mod boot;
#[cfg(not(feature = "std"))]
#[path = "../kernel/platform/boot_metrics.rs"]
mod boot_metrics;
#[cfg(not(feature = "std"))]
#[path = "../kernel/platform/cache.rs"]
mod cache;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/capability.rs"]
mod capability;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/channel.rs"]
mod channel;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/condvar.rs"]
mod condvar;
#[cfg(not(feature = "std"))]
#[path = "../kernel/platform/console.rs"]
mod console;
#[cfg(not(feature = "std"))]
#[path = "../kernel/bsd/elf.rs"]
mod elf;
#[cfg(not(feature = "std"))]
#[path = "../kernel/libkern/entropy.rs"]
mod entropy;
#[cfg(feature = "linux-abi")]
#[path = "../kernel/bsd/linux_elf.rs"]
mod linux_elf;
#[cfg(not(feature = "std"))]
#[path = "../drivers/block/sdhci.rs"]
mod sdhci;
/// Without the `linux-abi` feature the Linux image type still exists as an
/// uninhabited placeholder so the task plumbing can carry `Option<LinuxImage>`
/// (always `None`) — but no Linux loader, syscall or ELF code is compiled.
#[cfg(not(feature = "linux-abi"))]
mod linux_elf {
    #[allow(dead_code)]
    #[derive(Copy, Clone)]
    pub struct LinuxImage;
}
#[cfg(not(feature = "std"))]
#[path = "../kernel/bsd/elf_loader.rs"]
mod elf_loader;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/exceptions.rs"]
mod exceptions;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/lse.rs"]
mod lse;
#[cfg(not(feature = "std"))]
#[path = "../kernel/platform/fb_log.rs"]
mod fb_log;
#[cfg(not(feature = "std"))]
// `fdt` and `devices` are shared with the library instead of being compiled a
// second time here: one implementation, one set of host tests, and the bin only
// adds the hardware half. Both stay reachable as `crate::fdt` / `crate::devices`.
pub use silver_microkernel::devices;
pub use silver_microkernel::fdt;
#[cfg(feature = "gdb-stub")]
#[path = "../kernel/libkern/debug.rs"]
mod debug;
#[path = "../kernel/iokit/driver_resources.rs"]
mod driver_resources;
#[cfg(not(feature = "std"))]
#[path = "../kernel/platform/fog.rs"]
mod fog;
#[cfg(not(feature = "std"))]
#[path = "../kernel/platform/fog_validate.rs"]
mod fog_validate;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/frame_allocator.rs"]
mod frame_allocator;
#[cfg(feature = "gdb-stub")]
mod gdb;
#[cfg(not(feature = "std"))]
#[path = "../drivers/serial/geni_uart.rs"]
mod geni_uart;
#[cfg(all(not(feature = "std"), feature = "fog", not(feature = "fog-drm-test")))]
#[path = "../drivers/input/nvt_touch.rs"]
mod nvt_touch;
#[cfg(all(not(feature = "std"), feature = "fog", not(feature = "fog-drm-test")))]
#[path = "../drivers/input/synaptics_s3910.rs"]
mod synaptics_s3910;
#[cfg(all(not(feature = "std"), feature = "fog", not(feature = "fog-drm-test")))]
#[path = "../kernel/iokit/osk.rs"]
mod osk;
#[cfg(not(feature = "std"))]
#[path = "../drivers/irq/gic.rs"]
mod gic;
#[path = "../drivers/irq/gicv3.rs"]
mod gicv3;
#[path = "../kernel/conf/gicv3_policy.rs"]
mod gicv3_policy;
#[cfg(not(feature = "std"))]
#[path = "../kernel/platform/interrupts.rs"]
mod interrupts;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/ipc.rs"]
mod ipc;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/port.rs"]
mod port;
#[path = "../kernel/conf/irq_policy.rs"]
mod irq_policy;
#[cfg(all(not(feature = "std"), feature = "linux-abi"))]
#[path = "../drivers/display/ivshmem.rs"]
mod ivshmem;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/kernel_stack.rs"]
mod kernel_stack;
#[path = "../kernel/libkern/log.rs"]
mod log;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/memory.rs"]
mod memory;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/mmu/mod.rs"]
mod mmu;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/mutex.rs"]
mod mutex;
mod panic;
#[path = "../kernel/platform/pci_boot.rs"]
mod pci_boot;
#[cfg(not(feature = "std"))]
#[path = "../drivers/serial/pl011.rs"]
mod pl011;
#[path = "../drivers/serial/ns16550.rs"]
mod ns16550;
#[cfg(not(feature = "std"))]
#[path = "../kernel/platform/platform.rs"]
mod platform;
#[path = "../kernel/platform/power.rs"]
mod power;
#[path = "../kernel/platform/pm.rs"]
mod pm;
#[path = "../kernel/platform/ram_log.rs"]
mod ram_log;
#[path = "../kernel/platform/rtc.rs"]
mod rtc;
// The boot stub mirrors this policy in assembly; the Rust copy exists for
// host boundary tests, so the binary itself does not call these items.
#[path = "../kernel/platform/display.rs"]
mod display;
#[cfg(feature = "linux-abi")]
#[path = "../kernel/platform/drm.rs"]
mod drm;
#[cfg(feature = "linux-abi")]
#[path = "../kernel/bsd/linux_abi/mod.rs"]
mod linux_abi;
#[cfg(feature = "linux-abi")]
#[path = "../kernel/bsd/linux_fd.rs"]
mod linux_fd;
#[cfg(feature = "linux-abi")]
#[path = "../kernel/bsd/linux_signal.rs"]
mod linux_signal;
#[path = "../kernel/bsd/procfs.rs"]
mod procfs;
#[allow(dead_code)]
#[path = "../kernel/libkern/reloc.rs"]
mod reloc;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/scheduler/mod.rs"]
mod scheduler;
#[cfg(not(feature = "std"))]
#[path = "../kernel/platform/seed.rs"]
mod seed;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/semaphore.rs"]
mod semaphore;
#[cfg(not(feature = "std"))]
#[path = "../kernel/bsd/sfs.rs"]
mod sfs;
#[path = "../kernel/bsd/sfs_format.rs"]
mod sfs_format;
#[path = "../kernel/mach/smp.rs"]
mod smp;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/syscall.rs"]
mod syscall;
#[path = "../kernel/bsd/sysfs.rs"]
mod sysfs;
#[cfg(not(feature = "std"))]
#[path = "../kernel/platform/timer.rs"]
mod timer;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/user_memory.rs"]
mod user_memory;
#[path = "../kernel/mach/user_program.rs"]
mod user_program;
#[cfg(not(feature = "std"))]
#[path = "../kernel/bsd/vfs.rs"]
mod vfs;
#[path = "../drivers/block/virtio_blk.rs"]
mod virtio_blk;
#[path = "../drivers/display/virtio_gpu.rs"]
mod virtio_gpu;
#[path = "../drivers/input/virtio_input.rs"]
mod virtio_input;
#[path = "../drivers/char/virtio_rng.rs"]
mod virtio_rng;
#[cfg(not(feature = "std"))]
#[path = "../kernel/mach/wait_queue.rs"]
mod wait_queue;
#[cfg(all(not(feature = "std"), feature = "smp"))]
#[path = "../kernel/platform/watchdog.rs"]
mod watchdog;

#[cfg(not(feature = "std"))]
use core::panic::PanicInfo;

/// C-ABI entry point called from the pre-relocation boot stub. Kept in the
/// binary (not the shared library) so the host-testable module does not emit
/// a second global symbol when Cargo links both crates.
#[no_mangle]
#[inline(never)]
pub unsafe extern "C" fn fog_validate_relocation(
    dtb: *const u8,
    dst_start: u64,
    dst_end: u64,
    src_start: u64,
    src_end: u64,
) -> u64 {
    fog_validate::validate_relocation(dtb, dst_start, dst_end, src_start, src_end)
}

#[cfg(all(feature = "std", feature = "no_std"))]
compile_error!("Features 'std' and 'no_std' are mutually exclusive");

#[cfg(all(not(feature = "std"), not(target_arch = "aarch64")))]
compile_error!("The bare-metal kernel currently supports only AArch64");

#[cfg(not(feature = "std"))]
#[no_mangle]


#[no_mangle]
pub extern "C" fn kernel_main() -> ! {
    // Uptime starts at kernel entry, not at the late timer init. The system
    // counter is already running from firmware, so capture it before any
    // storage/seed work that can take tens of seconds.
    timer::capture_base();

    // Per-CPU identity first: every scheduler/lock path reads TPIDR_EL1.
    smp::init_cpu(0);

    // Fog: prove the machine from the live FDT before any device is touched.
    // `probe` only reads; it publishes the platform identity, the UART base
    // and one FDT-derived frame-allocator window. If the tree is missing or
    // not a khaje/SM6225 board, nothing is forced and the boot path fails
    // closed instead of inventing a map.
    #[cfg(feature = "fog")]
    let boot_params = boot::get().unwrap_or(boot::BootParams::zero());
    #[cfg(feature = "fog")]
    let fog_info = fog::probe(&boot_params);
    #[cfg(feature = "fog")]
    if fog_info.valid {
        memory::set_fog_available(fog_info.memory.start as usize, fog_info.memory.end as usize);
    }

    // QEMU keeps boot metrics on the serial console. Fog has a panel console
    // and also mirrors milestones into ramoops when that feature is enabled.
    #[cfg(not(feature = "fog"))]
    boot_metrics::mark_boot_start();

    // The ramoops console zone lives in reserved DRAM; on QEMU ram_log is a
    // no-op (the UART is the channel).
    // The boot stub has already installed the high-half alias, so this runs
    // before mmu::init() and keeps early milestones.
    ram_log::init();
    ram_log::log("KERNEL ENTRY");

    // The gunyah-vm profile runs identity-mapped from the boot stub, so the
    // high-half rebuild is deliberately skipped for this diagnostic build.
    #[cfg(not(feature = "gunyah-vm"))]
    mmu::init();
    #[cfg(feature = "gunyah-vm")]
    {
        // Identity profile: no high-half rebuild, but the SMP self-test and the
        // AP cache path still need this CPU's read-back SCTLR in the record.
        cache::record_boot_current();
    }

    // Devices before the console: on a new machine the tree is what names the
    // UART, so the console cannot be chosen before the tree is read. Parsing
    // needs the MMU (it reads through `phys_to_virt`), hence the order.
    // QEMU without a DTB keeps the fixed PL011/PCI table; fog gets the UART
    // base/size/INTID from its node. A missing/disabled node binds nothing.
    boot::console::init();

    #[cfg(feature = "fog")]
    {
        // Put the panel up before the banner so the memory map, device bindings
        // and ramoops reservation are visible on a phone with no UART. The
        // framebuffer comes from the live tree; the built-in panel is only a
        // last-resort fallback for a tree that omits it, and that is logged.
        #[cfg(feature = "fog-panel-builtin")]
        let panel = {
            console::write_str("PANEL: built-in SM6225 panel (bisect build)\r\n");
            Some(silver_microkernel::simplefb::FOG_PANEL)
        };
        #[cfg(not(feature = "fog-panel-builtin"))]
        let panel = fog::dtb_slice(&boot_params)
            .and_then(silver_microkernel::simplefb::from_fdt)
            .or_else(|| {
                console::write_str(
                    "PANEL: tree has no framebuffer, using built-in SM6225 panel\r\n",
                );
                Some(silver_microkernel::simplefb::FOG_PANEL)
            });
        if let Some(panel) = panel {
            crate::display::set_panel(panel);
            crate::fb_log::init(panel);
        }
        fog::log_banner(&boot_params, &fog_info);
        console::write_str("SILVER MMU OK\r\n");
        if !fog_info.valid || fog_info.memory.is_empty() {
            console::write_str("SILVER FOG HALT: no proven frame-allocator window\r\n");
            loop {
                core::hint::spin_loop();
            }
        }
    }
    ram_log::log("MMU OK");

    // Only the fog banner prints the heap base after the self-tests; the QEMU
    // path reports it at allocation time inside `boot::mem`.
    #[allow(unused_variables)]
    let (heap_base, heap_probe) = boot::mem::init();

    // The phone has no hardware keyboard. Bring up the panel touch controller
    // and paint the collapsible on-screen keyboard after the boot log is up.
    // Deliberately *after* `boot::interrupts::init()`: that step arms the
    // `fog-auto-reset` watchdog on the timer tick, and a touch bring-up that
    // wedges the CPU must still return the unit to Android.

    // Mount the on-disk SFS in streaming mode: the kernel owns one block
    // device and reads 512-byte blocks on demand through a bounded cache
    // instead of loading the whole image into RAM. Additive: a missing device
    // leaves the boot path unchanged.
    if sfs::load() {
        sfs::report();
        ram_log::log("KSFS loaded");
    }

    boot::selftest::run();

    drop(heap_probe);
    #[cfg(feature = "fog")]
    {
        console::write_str("SILVER FRAME ALLOCATOR OK\r\nSILVER HEAP OK base=0x");
        console::write_hex_u64(heap_base as u64);
        console::write_str("\r\n");
    }

    boot::interrupts::init();

    // Touch and the on-screen keyboard are brought up lazily from the
    // scheduler idle loop (`osk::poll`), not here: that path runs with
    // interrupts enabled, so the fog auto-reset deadline armed just above can
    // still fire if the touch controller wedges the CPU.

    vfs::init();
    // The kernel streams SFS reads from the selected block device. Mount the
    // image before seeding so an image that already carries the Android
    // runtime can suppress the RamFS copy.
    if sfs::loaded() {
        let _ = vfs::mkdir("/", "/sfs");
        if vfs::mount("/", "/sfs", "sfs", "", 0, |_| false).is_ok() {
            crate::log_info_why!("vfs", "kernel image is readable", "mounted /sfs");
            ram_log::log("KSFS mounted");
            // The same image also provides the Android root: image `lib64/`
            // appears at /system/lib64 and image `com.android.runtime/` at
            // /apex/com.android.runtime.
            let _ = vfs::mkdir("/", "/system");
            if vfs::mount("/", "/system", "sfs", "", 0, |_| false).is_ok() {
                ram_log::log("KSFS /system");
            }
            let _ = vfs::mkdir("/", "/apex");
            if vfs::mount("/", "/apex", "sfs", "", 0, |_| false).is_ok() {
                ram_log::log("KSFS /apex");
            }
            // Android's writable state: the runtime refuses to start when
            // ANDROID_DATA points at a read-only tree. A ramfs keeps the
            // image immutable; persistence can come later with a data image.
            let _ = vfs::mkdir("/", "/data");
            if vfs::mount("/", "/data", "ramfs", "", 0, |_| false).is_ok() {
                ram_log::log("KSFS /data");
            }
            // Android storage staging: zygote prepares /mnt/user/<user> and
            // bind-mounts it over /storage for each app; with no init these
            // tmpfs mounts must already exist and be writable.
            for point in ["/mnt", "/storage"] {
                let _ = vfs::mkdir("/", point);
                if vfs::mount("/", point, "ramfs", "", 0, |_| false).is_ok() {
                    ram_log::log("storage ramfs");
                }
            }
            // Zygote's MountEmulatedStorage expects these staging directories
            // to exist below /mnt before it prepares/mounts per-user storage.
            // Without init there is no vold to create them.
            for dir in [
                "/mnt/user", "/mnt/user/0",
                "/mnt/user_de", "/mnt/user_de/0",
                "/mnt/pass_through", "/mnt/pass_through/0",
                "/mnt/installer", "/mnt/installer/0",
                "/mnt/androidwritable", "/mnt/androidwritable/0",
                "/mnt/asec", "/mnt/expand",
                "/mnt/runtime", "/mnt/runtime/default",
            ] {
                let _ = vfs::mkdir("/", dir);
            }
            // The runtime creates its cache directory with a single mkdir, not
            // recursively; give it the parents up front.
            let _ = vfs::mkdir("/", "/data/dalvik-cache");
            let _ = vfs::mkdir("/", "/data/dalvik-cache/arm64");
            // Service state belongs in RAM, not on the image: OpenRC writes
            // `/run/openrc` and `/var/log` on every boot.
            for point in ["/sfs/run", "/sfs/var"] {
                let _ = vfs::mkdir("/", point);
                if vfs::mount("/", point, "ramfs", "", 0, |_| false).is_ok() {
                    ram_log::log("service ramfs");
                }
            }
            // Install the app bundles on first boot (or after a size change).
            seed::seed_apps();
            // `--gpu` attaches a virtio-gpu; the driver sets up a 2D scanout
            // and draws a test pattern when the device is present.
            // `--device virtio-keyboard-pci` (or tablet) feeds
            // /dev/input/event0; a missing device changes nothing.
            virtio_input::init();
            virtio_rng::init();
            let virtio_display = virtio_gpu::init();
            #[cfg(feature = "linux-abi")]
            if virtio_display || display::available() {
                drm::report();
            }
        }
    }
    seed::seed();
    #[cfg(not(feature = "fog"))]
    vfs::run_self_test();
    crate::log_info!("vfs", "seed complete");
    ram_log::log("VFS+SEED OK");
    if silver_microkernel::bundle_sig::signatures_enabled() {
        console::write_str("BUNDLE SIGNATURES: ENFORCED\r\n");
    } else {
        console::write_str("BUNDLE SIGNATURES: none (integrity only)\r\n");
    }

    boot::start::run()
}

#[cfg(not(feature = "std"))]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    {
        crate::panic::banner(crate::panic::RUST_PANIC, "rust panic");
        if let Some(location) = info.location() {
            console::write_str("panic at ");
            console::write_str(location.file());
            console::write_str(":");
            console::write_dec_u64(location.line() as u64);
            console::write_str("\r\n");
        }
        if let Some(message) = info.message().as_str() {
            console::write_str("panic msg ");
            console::write_str(message);
            console::write_str("\r\n");
        }
    }
    crate::panic::park(crate::panic::RUST_PANIC, 0, 0, 0)
}

#[cfg(feature = "std")]
fn main() {}
