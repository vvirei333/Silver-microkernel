//! Real-hardware FDT facts: Lenovo Legion Y700 Gen 3 (TB321FU, SM8650).
//!
//! The blob was pulled read-only from the live Android:
//!   adb exec-out 'su -c "cat /sys/firmware/fdt"'
//! This test is the gate that the host-side platform code understands the
//! actual tablet, not just QEMU virt.

use crate::board;
use crate::fdt::{Fdt, Region, select_allocator_window};

const BLOB: &[u8] = include_bytes!("../tests/data/y700.fdt");

#[test]
fn y700_fdt_facts() {
    let fdt = Fdt::new(BLOB).expect("Y700 DTB parses");
    assert_eq!(fdt.total_size(), BLOB.len());

    println!("model       = {:?}", fdt.root_model());
    println!("compatible  = {:?}", fdt.root_compatible_all());
    println!("stdout      = {:?}", fdt.chosen_stdout());

    let uart = fdt.find_uart().expect("debug UART present");
    println!("uart base   = {:#x} debug={} irq={:?} clock={:?}",
             uart.base, uart.debug, uart.irq, uart.clock);
    assert_eq!(uart.base, 0x0089_c000);
    assert!(uart.debug, "qcom,geni-debug-uart must be preferred");
    assert_eq!(uart.irq, Some(0x1ce + 32));

    let gic = fdt.gic().expect("GIC present");
    println!("gic kind    = {:?} dist={:#x} second={:#x} second_size={:#x} stride={:#x}",
             gic.kind, gic.distributor, gic.second, gic.second_size, gic.stride);
    assert_eq!(gic.distributor, 0x1710_0000);
    assert_eq!(gic.second, 0x1718_0000);
    assert_eq!(gic.kind, crate::fdt::GicKind::V3);
    assert!(gic.second_size >= 0x10_0000, "GICR must cover eight CPUs");
    println!("timer irq   = {:?}", fdt.timer_irq());

    let ro = fdt.ramoops().expect("ramoops reservation");
    println!("ramoops     = {:#x}..{:#x} console={:#x} pmsg={:#x}",
             ro.region.start, ro.region.end, ro.console_size, ro.pmsg_size);
    assert_eq!(ro.region.start, 0xa200_0000);
    assert_eq!(ro.region.size(), 0x40_0000);
    assert_eq!(ro.console_size, 0x20_0000);
    assert_eq!(ro.pmsg_size, 0x20_0000);

    let mut mem = [Region::new(0, 0); 32];
    let n = fdt.memory_regions(&mut mem);
    println!("memory regions: {n}");
    let mut high = false;
    for r in &mem[..n] {
        println!("  {:#012x}..{:#012x} {:>8} MiB", r.start, r.end, r.size() / (1 << 20));
        if r.size() >= 0x1_8000_0000 && r.start >= 0x8_0000_0000 {
            high = true;
        }
    }
    assert!(high, "the 6 GiB high window must be advertised");

    let mut res = [Region::new(0, 0); 128];
    let nr = fdt.reserved_regions(&mut res).unwrap_or(0);
    println!("reserved regions: {nr}");

    let window = select_allocator_window(&mem[..n], &mut res[..nr], 4096, 16_384)
        .expect("a 64 MiB allocator window exists");
    println!("allocator window = {:#x}..{:#x} ({} MiB)",
             window.start, window.end, window.size() / (1 << 20));
    assert!(window.size() >= 64 << 20);
    assert_eq!(window.start & 0xfff, 0);

    // Board identity: the root compatible is board-level ("qcom,kirby"), so the
    // SoC must be resolved from msm-id/board-id, not guessed from a string.
    let compat = fdt.root_compatible_all().unwrap_or("");
    println!("board kind  = {:?}", board::kind_from_compatible(compat));
}
