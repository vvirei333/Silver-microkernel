use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    // The EL0 userspace is OS content and lives in the WerewolfOS distribution
    // repository; this kernel repository stays clean like the Linux tree. The
    // distribution passes SILVER_USERSPACE_DIR, and a sibling checkout is
    // found automatically for local development.
    let os_dir = env::var_os("SILVER_OS_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            // Either a standalone kernel checkout next to WerewolfOS, or the
            // kernel submodule inside the distribution (parent/os).
            let parent = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap())
                .parent()
                .map(PathBuf::from)?;
            for candidate in [parent.join("os"), parent.join("WerewolfOS").join("os")] {
                if candidate.is_dir() {
                    return Some(candidate);
                }
            }
            None
        })
        .unwrap_or_else(|| PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()));
    let userspace_dir = env::var_os("SILVER_USERSPACE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| os_dir.join("userspace"));
    println!("cargo:rerun-if-env-changed=SILVER_USERSPACE_DIR");
    println!("cargo:rerun-if-env-changed=SILVER_OS_DIR");
    println!("cargo:rerun-if-changed={}", userspace_dir.display());
    let embed_userspace = userspace_dir.join("Cargo.toml").is_file();
    if !embed_userspace {
        println!(
            "cargo:warning=no distribution userspace at {}; building a bare kernel with empty EL0 payloads (set SILVER_USERSPACE_DIR for a bootable OS image)",
            userspace_dir.display()
        );
    }
    // Cargo does not treat a feature flip as a build-script input, but the
    // userspace sub-build depends on these: without them the kernel can embed
    // a silverd compiled without the Android services.
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_LINUX_ABI");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_FOG_DRM_TEST");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_ANDROID_PERSONALITY");
    // One source of truth for the release version: Cargo.toml. Modules use
    // `env!("SILVER_VERSION")`, and the userspace sub-build receives the same
    // value, so the kernel banner, `uname` and `utsname` can never disagree.
    let version = env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION");
    println!("cargo:rustc-env=SILVER_VERSION={version}");
    println!("cargo:rerun-if-changed=kernel/platform/logo.txt");
    if env::var_os("CARGO_FEATURE_NO_STD").is_none() {
        return;
    }

    // Link the kernel at the platform's load address: QEMU `virt` and the
    // Redmi 10C both use 0x4000_0000, while the fog linker script records the
    // ABL hand-over address. The script also defines `__dram_base` for the
    // boot stub and `mmu.rs`.
    let linker = if env::var_os("CARGO_FEATURE_OSSI").is_some() {
        "linker_ossi.ld"
    } else if env::var_os("CARGO_FEATURE_FOG").is_some() {
        "linker_fog.ld"
    } else {
        "linker.ld"
    };
    println!("cargo:rustc-link-arg=-T{linker}");

    // Placement override for a board bootloader. The linker script keeps the
    // QEMU defaults and only uses these when `--defsym` defines them, so a
    // default build is unchanged. `SILVER_DRAM_BASE` is where the loader puts
    // DRAM (the MMU's identity alias and the boot stub read it); `SILVER_LINK_PA`
    // is where the image is loaded; `SILVER_KERNEL_VIRT_BASE` is the high-half
    // window and should not change in practice.
    for (var, sym) in [
        ("SILVER_LINK_PA", "__silver_link_pa"),
        ("SILVER_DRAM_BASE", "__silver_dram_base"),
        ("SILVER_KERNEL_VIRT_BASE", "__silver_kernel_virt_base"),
    ] {
        println!("cargo:rerun-if-env-changed={var}");
        let Ok(raw) = env::var(var) else { continue };
        let text = raw.trim();
        let value = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
            Some(hex) => u64::from_str_radix(hex, 16),
            None => text.parse::<u64>(),
        }
        .unwrap_or_else(|_| panic!("{var} must be a decimal or 0x-prefixed u64, got {raw:?}"));
        assert!(
            value % 0x1000 == 0,
            "{var}=0x{value:x} is not page aligned (the image is mapped by page)"
        );
        println!("cargo:rustc-link-arg=--defsym={sym}=0x{value:x}");
    }

    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());

    // Bundle signing key. `SILVER_BUNDLE_PUBKEY` wins; otherwise a checked-in
    // `keys/bundle_ed25519.pub` (64 hex characters) is used. No key means the
    // kernel stays in integrity-only mode, so default builds keep working.
    println!("cargo:rerun-if-changed=keys/bundle_ed25519.pub");
    println!("cargo:rerun-if-env-changed=SILVER_BUNDLE_PUBKEY");
    let key = env::var("SILVER_BUNDLE_PUBKEY")
        .ok()
        .or_else(|| fs::read_to_string(root.join("keys").join("bundle_ed25519.pub")).ok());
    if let Some(text) = key {
        let text = text.trim();
        assert!(
            text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "bundle public key must be 64 hex characters"
        );
        println!("cargo:rustc-env=SILVER_BUNDLE_PUBKEY={text}");
    }
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"))
        .join("userspace");
    if embed_userspace {
        let profile = env::var("PROFILE").unwrap();
        let cargo = env::var_os("CARGO").unwrap();
        let mut command = Command::new(cargo);
        // The kernel's RUSTFLAGS (linker script selection) must NOT leak into the
        // userspace sub-build: userspace has its own `-Tlinker.ld` in
        // userspace/.cargo/config.toml, and an inherited CARGO_ENCODED_RUSTFLAGS
        // would override it and link the user binaries at the wrong address.
        command
            .env("SILVER_VERSION", &version)
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .current_dir(&userspace_dir)
            .arg("build")
            .arg("--target")
            .arg("aarch64-unknown-none")
            .arg("--target-dir")
            .arg(&target_dir);
        // Always release: a debug-profile userspace ELF carries ~700 KiB of
        // debug info and overflows the 1 MiB kernel heap at VFS seed time.
        {
            let _ = profile;
            command.arg("--release");
        }
        // User ELFs must link at the same base the kernel validates against
        // (`elf::USER_IMAGE_VA`, 0x4000_0000).
        // The Linux ABI is an optional module: when the kernel feature is off, the
        // shell must not expose `linuxrun` or its syscall wrapper.
        if env::var_os("CARGO_FEATURE_LINUX_ABI").is_some() {
            command.arg("--features").arg("linux-abi");
        }
        if env::var_os("CARGO_FEATURE_FOG_DRM_TEST").is_some() {
            command.arg("--features").arg("fog-drm-test");
        }
        if env::var_os("CARGO_FEATURE_ANDROID_PERSONALITY").is_some() {
            command.arg("--features").arg("android-personality");
        }
        let status = command
            .status()
            .expect("failed to invoke userspace cargo build");
        assert!(status.success(), "userspace ELF build failed");
    }


    if env::var_os("CARGO_FEATURE_BINDER_PROBE").is_some() {
        build_binder_probe(&root);
    }
    if env::var_os("CARGO_FEATURE_BIONIC_PROBE").is_some()
        && os_dir.join("scripts").join("bionic").join("build-silverprop.sh").is_file()
    {
        // Bionic has no init/property area in this image, so libbinder would
        // wait forever for servicemanager. Rebuild the freestanding property
        // shim whenever its source changes so the embedded copy is current.
        println!("cargo:rerun-if-changed={}", os_dir.join("scripts/bionic/silverprop.c").display());
        let shim = root.join("build").join("bionic").join("libsilverprop.so");
        let status = Command::new("sh")
            .arg(os_dir.join("scripts").join("bionic").join("build-silverprop.sh"))
            .arg(&shim)
            .status()
            .expect("failed to build the silverprop shim");
        assert!(status.success(), "silverprop shim build failed");
    }

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    for (binary, embedded) in [
        ("silver_userspace", "silver_userspace.elf"),
        ("silverd", "silverd.elf"),
        ("scout", "scout.elf"),
        ("android_init", "android_init.elf"),
        ("android_echo", "android_echo.elf"),
        ("android_probe", "android_probe.elf"),
        ("binderd", "binderd.elf"),
        ("dragon", "dragon.elf"),
        ("chimera", "chimera.elf"),
        ("silvershell", "silvershell.elf"),
        ("ls", "ls.elf"),
        ("cat", "cat.elf"),
        ("echo", "echo.elf"),
        ("say", "say.elf"),
        ("sl", "sl.elf"),
        ("utils", "utils.elf"),
        ("secprobe", "secprobe.elf"),
        ("uart_driver", "uart_driver.elf"),
        ("net_driver", "net_driver.elf"),
        ("net_server", "net_server.elf"),
        // Seeded into the VFS (see src/seed.rs) so `run bin/hello` exercises the
        // dynamic ELF loader and `run bin/crash` exercises EL0 fault containment;
        // deliberately NOT in user_program::image.
        ("bigdir", "bigdir.elf"),
        ("bigfile", "bigfile.elf"),
        ("writeprobe", "writeprobe.elf"),
        ("regprobe", "regprobe.elf"),
        ("scopeprobe", "scopeprobe.elf"),
        ("hello", "hello.elf"),
        ("crash", "crash.elf"),
    ] {
        // The userspace sub-build above is always `--release`, regardless of
        // the kernel profile. Copy from `release/`, not `PROFILE`: a debug
        // kernel used to embed a stale debug userspace ELF (1+ MiB, wrong
        // dispatch) whenever one happened to exist.
        let elf = target_dir
            .join("aarch64-unknown-none")
            .join("release")
            .join(binary);
        let out = out_dir.join(embedded);
        if embed_userspace {
            fs::copy(&elf, &out).unwrap_or_else(|error| {
                panic!("failed to embed {}: {error}", elf.display());
            });
        } else {
            // A kernel-only build has no EL0 payloads. The boot path then
            // needs an init from the distribution image; the placeholders
            // keep the embedded-resource structure valid.
            fs::write(&out, []).expect("write empty EL0 placeholder");
        }
    }
}

/// Builds `tests/linux/binder.c` with whichever AArch64 GCC is available and
/// leaves a zero-byte placeholder when none is. The seed then simply skips it,
/// so a host without a cross compiler still builds every profile.
fn build_binder_probe(root: &std::path::Path) {
    let out = root.join("build").join("linux-binder");
    let _ = fs::create_dir_all(out.parent().unwrap());
    println!("cargo:rerun-if-changed=tests/linux/binder.c");
    println!("cargo:rerun-if-changed=tests/linux/binder.ld");
    for compiler in ["aarch64-linux-gnu-gcc", "aarch64-none-elf-gcc"] {
        let ok = Command::new(compiler)
            .arg("--version")
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        if !ok {
            continue;
        }
        let status = Command::new(compiler)
            .args([
                "-nostdlib",
                "-static",
                "-T",
                "tests/linux/binder.ld",
                "-o",
            ])
            .arg(&out)
            .arg(root.join("tests/linux/binder.c"))
            .status();
        if status.map(|s| s.success()).unwrap_or(false) {
            return;
        }
    }
    let _ = fs::write(&out, []);
}

