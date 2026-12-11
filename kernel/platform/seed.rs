//! Initramfs-style bootstrap files seeded into the VFS at boot.
//!
//! These are byte blobs, not programs: `hello.elf` is built by `build.rs`
//! alongside every other userspace binary but is deliberately absent from
//! `user_program::image`. The only way to run it is the dynamic loader
//! (`run bin/hello`), which reads it back out of the VFS and ELF-loads it —
//! proving the loader path without embedding the program in the kernel.

/// The `hello` EL0 (userspace) program, loaded dynamically by `run bin/hello`.
pub const HELLO_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hello.elf"));
/// Filesystem sandbox probe: `run /bin/writeprobe` must fail to write `/sfs`.
pub const WRITEPROBE_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/writeprobe.elf"));
/// Register-preservation probe: `run /bin/regprobe` (status 0 = all kept).
pub const REGPROBE_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/regprobe.elf"));
/// Manifest-scope probe: installed under `/sfs/apps` with a write grant.
pub const SCOPEPROBE_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/scopeprobe.elf"));
/// The write prefix the probe's manifest grants. The manifest is generated at
/// boot so its `sha256=` line always covers the exact embedded ELF bytes.
/// The `crash` EL0 (userspace) program, loaded dynamically by `run bin/crash`. It writes
/// to `0x0` so the EL0 fault handler has a deterministic way to be exercised.
pub const CRASH_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/crash.elf"));
/// `dragon`: EL0 power/energy and memory-pressure policy daemon.
pub const DRAGON_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/dragon.elf"));
/// `chimera`: EL0 battery chemistry, thermal model and charger relay.
pub const CHIMERA_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/chimera.elf"));
/// Direct KMS probe for a fog panel. Built out-of-tree (tests/linux/drmkms.c)
/// so this diagnostic does not pull libdrm or a full userspace rootfs into the
/// kernel; only the `fog-drm-test` image embeds it.
#[cfg(feature = "fog-drm-test")]
pub const DRMKMS_ELF: &[u8] = include_bytes!("../build/drmkms");

/// Freestanding `/dev/binder` probe, built by `build.rs` when the
/// `binder-probe` feature is on. An empty blob means no cross compiler was
/// available; the seed then skips it and the shell says so.
#[cfg(feature = "binder-probe")]
pub const BINDER_ELF: &[u8] = include_bytes!("../../build/linux-binder");

/// The staged bionic runtime for the opt-in `bionic-probe` image. The files
/// come from the device's GSI (`scripts/stage-bionic.sh`); an image without
/// the feature carries none of them.
#[cfg(feature = "bionic-probe")]
macro_rules! bionic {
    ($name:literal) => {
        include_bytes!(concat!("../../build/bionic/", $name))
    };
}
#[cfg(feature = "bionic-probe")]
const BIONIC_BIN: [(&str, &[u8]); 4] = [
    ("/system/bin/linker64", bionic!("linker64")),
    ("/system/bin/bootstrap/linker64", bionic!("linker64")),
    ("/system/bin/service", bionic!("service")),
    ("/system/bin/servicemanager", bionic!("servicemanager")),
];
#[cfg(feature = "bionic-probe")]
const BIONIC_LIBS: [(&str, &[u8]); 22] = [
    ("/system/lib64/libc.so", bionic!("libc.so")),
    ("/system/lib64/libm.so", bionic!("libm.so")),
    ("/system/lib64/libdl.so", bionic!("libdl.so")),
    ("/system/lib64/libdl_android.so", bionic!("libdl_android.so")),
    ("/system/lib64/libc++.so", bionic!("libc++.so")),
    ("/system/lib64/libstdc++.so", bionic!("libstdc++.so")),
    ("/system/lib64/libutils.so", bionic!("libutils.so")),
    ("/system/lib64/libcutils.so", bionic!("libcutils.so")),
    ("/system/lib64/liblog.so", bionic!("liblog.so")),
    ("/system/lib64/libbase.so", bionic!("libbase.so")),
    ("/system/lib64/libbinder.so", bionic!("libbinder.so")),
    ("/system/lib64/libapexsupport.so", bionic!("libapexsupport.so")),
    ("/system/lib64/libvndksupport.so", bionic!("libvndksupport.so")),
    ("/system/lib64/libvintf.so", bionic!("libvintf.so")),
    ("/system/lib64/libtinyxml2.so", bionic!("libtinyxml2.so")),
    ("/system/lib64/libz.so", bionic!("libz.so")),
    ("/system/lib64/libselinux.so", bionic!("libselinux.so")),
    ("/system/lib64/libperfetto_c.so", bionic!("libperfetto_c.so")),
    ("/system/lib64/libpcre2.so", bionic!("libpcre2.so")),
    ("/system/lib64/libpackagelistparser.so", bionic!("libpackagelistparser.so")),
    ("/system/lib64/libsilverprop.so", bionic!("libsilverprop.so")),
    ("/system/lib64/libsilverboot.so", bionic!("libsilverboot.so")),
];

/// Built-in apps, installed into `/sfs` and launched from there by SilverHome.

/// Installs the built-in app bundles into the mounted SFS. Called after
/// `/sfs` is mounted; a file whose size already matches is left untouched.
pub fn seed_apps() {
    // One directory per install root. `mkdir` fails when it already exists,
    // which is the normal case after the first boot; a genuinely broken path
    // shows up as a failed install below.
    let _ = crate::vfs::mkdir("/", "/sfs/apps");
    for (path, image) in [("/sfs/apps/scopeprobe.elf", SCOPEPROBE_ELF)] {
        match crate::vfs::file_len("/", path) {
            Ok(length) if length == image.len() => continue,
            _ => {}
        }
        if crate::vfs::seed_file("/", path, image).is_err() {
            crate::console::write_str("SEED: failed to install app into /sfs\r\n");
        }
    }

    // The manifest is regenerated so the digest always matches the embedded
    // probe. A stale manifest would make `run` fail closed, which is visible
    // immediately and safer than trusting an old hash.
    use core::fmt::Write as _;
    let digest = silver_microkernel::sha256::digest(SCOPEPROBE_ELF);
    let mut manifest = alloc::string::String::from(
        "# scopeprobe: scoped writes, quota and integrity\nwrite=/sfs/probe-scope\nquota=8:5\nsha256=",
    );
    for byte in digest {
        let _ = write!(&mut manifest, "{byte:02x}");
    }
    manifest.push('\n');
    // Only when it actually differs: the manifest used to be rewritten on every
    // boot, so booting a tracked `disk.img` mutated it even when the embedded
    // ELF had not changed (the same-length digest line showed up as a binary
    // diff in git after every run). The ELF above already skips on a size match.
    let current = crate::vfs::read_file("/", "/sfs/apps/scopeprobe.manifest");
    if current.as_deref() != Ok(manifest.as_bytes()) {
        if crate::vfs::seed_file("/", "/sfs/apps/scopeprobe.manifest", manifest.as_bytes()).is_err()
        {
            crate::console::write_str("SEED: failed to install scopeprobe manifest\r\n");
        }
    }
}

/// Seeds the bootstrap files into the already-initialized VFS.
pub fn seed() {
    /* Linux programs resolve uids through /etc/passwd; dbus-daemon refuses to
    serve a session bus without it. The image ships the same content under
    /sfs/etc, but the Linux read allowlist only sees the root VFS. */
    let _ = crate::vfs::mkdir("/", "/etc");
    for (path, contents) in [
        (
            "/etc/passwd",
            b"root:x:0:0:root:/tmp:/bin/sh\nuser:x:1000:1000:user:/tmp:/bin/sh\n".as_slice(),
        ),
        ("/etc/group", b"root:x:0:\nuser:x:1000:\n".as_slice()),
        (
            "/etc/nsswitch.conf",
            b"passwd: files\ngroup: files\nhosts: files\n".as_slice(),
        ),
        ("/etc/hostname", b"werewolf\n".as_slice()),
    ] {
        if crate::vfs::seed_file("/", path, contents).is_err() {
            crate::console::write_str("SEED: failed to seed ");
            crate::console::write_str(path);
            crate::console::write_str("\r\n");
        }
    }
    if crate::vfs::seed_file("/", "/bin/hello", HELLO_ELF).is_err() {
        crate::console::write_str("SEED: failed to seed /bin/hello\r\n");
    }
    if crate::vfs::seed_file("/", "/bin/crash", CRASH_ELF).is_err() {
        crate::console::write_str("SEED: failed to seed /bin/crash\r\n");
    }
    if crate::vfs::seed_file("/", "/bin/dragon", DRAGON_ELF).is_err() {
        crate::console::write_str("SEED: failed to seed /bin/dragon\r\n");
    }
    if crate::vfs::seed_file("/", "/bin/chimera", CHIMERA_ELF).is_err() {
        crate::console::write_str("SEED: failed to seed /bin/chimera\r\n");
    }
    if crate::vfs::seed_file("/", "/bin/regprobe", REGPROBE_ELF).is_err() {
        crate::console::write_str("SEED: failed to seed /bin/regprobe\r\n");
    }
    if crate::vfs::seed_file("/", "/bin/writeprobe", WRITEPROBE_ELF).is_err() {
        crate::console::write_str("SEED: failed to seed /bin/writeprobe\r\n");
    }
    #[cfg(feature = "bionic-probe")]
    // A disk image that already carries /system/lib64/libc.so is a complete
    // Android root; seeding the closure into RamFS would only duplicate ~85 MiB
    // of libraries and exhaust the kernel heap.
    if crate::vfs::file_len("/", "/system/lib64/libc.so").is_err() {
        let _ = crate::vfs::mkdir("/", "/system");
        let _ = crate::vfs::mkdir("/", "/system/bin");
        let _ = crate::vfs::mkdir("/", "/system/bin/bootstrap");
        let _ = crate::vfs::mkdir("/", "/system/lib64");
        for (path, image) in BIONIC_BIN.iter().chain(BIONIC_LIBS.iter()) {
            if crate::vfs::seed_file("/", path, image).is_err() {
                crate::console::write_str("SEED: failed to seed ");
                crate::console::write_str(path);
                crate::console::write_str("\r\n");
            }
        }
    }

    #[cfg(feature = "binder-probe")]
    if !BINDER_ELF.is_empty() && crate::vfs::seed_file("/", "/bin/linux-binder", BINDER_ELF).is_err() {
        crate::console::write_str("SEED: failed to seed /bin/linux-binder\r\n");
    }
    #[cfg(feature = "fog-drm-test")]
    if crate::vfs::seed_file("/", "/bin/drmkms", DRMKMS_ELF).is_err() {
        crate::console::write_str("SEED: failed to seed /bin/drmkms\r\n");
    }
}
