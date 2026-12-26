use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rustc-check-cfg=cfg(silver_limine)");
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let limine = env::var_os("SILVER_X86_LIMINE").is_some();
    let script = root.join(if limine {
        "linker-limine.ld"
    } else {
        "linker.ld"
    });
    println!("cargo:rerun-if-changed={}", script.display());
    println!("cargo:rustc-link-arg=-T{}", script.display());
    println!("cargo:rerun-if-env-changed=SILVER_X86_LIMINE");
    if limine {
        println!("cargo:rustc-cfg=silver_limine");
    }
    // The Limine build uses the higher-half linker layout and request section;
    // the Multiboot low-address image remains a separate build configuration.

    // Embed silverd as the x86 init and uart_driver as the recovery console.
    // Explicit environment overrides keep bring-up builds reproducible.
    println!("cargo:rerun-if-env-changed=SILVER_X86_USER_ELF");
    println!("cargo:rerun-if-env-changed=SILVER_X86_INIT_ELF");
    let parent = root.ancestors().nth(3).expect("workspace parent");
    let userspace = parent.join("WerewolfOS/os/userspace/target/x86_64-unknown-none/release");
    let init = env::var_os("SILVER_X86_INIT_ELF")
        .map(PathBuf::from)
        .unwrap_or_else(|| userspace.join("silverd"));
    let console = env::var_os("SILVER_X86_USER_ELF")
        .map(PathBuf::from)
        .unwrap_or_else(|| userspace.join("uart_driver"));
    for candidate in [&init, &console] {
        println!("cargo:rerun-if-changed={}", candidate.display());
    }
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    for (src, name) in [(&init, "silverd.elf"), (&console, "howler.elf")] {
        if !src.is_file() {
            panic!("required x86 userspace ELF missing: {}", src.display());
        }
        fs::copy(src, out_dir.join(name))
            .unwrap_or_else(|e| panic!("failed to embed user ELF {}: {e}", src.display()));
        println!(
            "cargo:warning=user ELF {} embedded from {}",
            name,
            src.display()
        );
    }
    let _ = Path::new("");
}
