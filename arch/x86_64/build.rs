use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let script = root.join("linker.ld");
    println!("cargo:rerun-if-changed={}", script.display());
    println!("cargo:rustc-link-arg=-T{}", script.display());
    // Limine request sections are kept in this ELF while the existing
    // Multiboot low-address image remains the active entry path. A separate
    // higher-half linker layout is required before Limine can transfer control.

    // Embed the x86_64 userspace ELF the boot image loads in ring3
    // (`runelf` in the shell). Default payload: WerewolfOS's `uart_driver`
    // (Howler) built for x86_64-unknown-none. `SILVER_X86_USER_ELF`
    // overrides the path (e.g. point it at `silvershell`). Without any
    // payload the image still boots; `runelf` then reports it missing.
    println!("cargo:rerun-if-env-changed=SILVER_X86_USER_ELF");
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(path) = env::var_os("SILVER_X86_USER_ELF") {
        candidates.push(PathBuf::from(path));
    }
    // manifest = <Projects>/Silver microkernel/arch/x86_64, so the
    // sibling distribution sits three levels up.
    if let Some(parent) = root.ancestors().nth(3) {
        candidates.push(
            parent
                .join("WerewolfOS")
                .join("os/userspace/target/x86_64-unknown-none/release/uart_driver"),
        );
    }
    for candidate in &candidates {
        println!("cargo:rerun-if-changed={}", candidate.display());
    }
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let dest = out_dir.join("uart_driver.elf");
    match candidates.iter().find(|p| p.is_file()) {
        Some(src) => {
            fs::copy(src, &dest)
                .unwrap_or_else(|e| panic!("failed to embed user ELF {}: {e}", src.display()));
            println!("cargo:warning=user ELF embedded from {}", src.display());
        }
        None => {
            fs::write(&dest, []).expect("write empty user ELF placeholder");
            println!(
                "cargo:warning=no x86_64 user ELF found (set SILVER_X86_USER_ELF); runelf will report it missing"
            );
        }
    }
    let _ = Path::new("");
}
