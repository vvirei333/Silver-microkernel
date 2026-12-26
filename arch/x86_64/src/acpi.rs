//! Read-only ACPI MADT topology discovery for the x86 PC path.
use crate::serial::{write_hex, write_str, write_u64};

#[repr(C, packed)]
struct Header {
    signature: [u8; 4],
    length: u32,
    _rest: [u8; 32],
}

fn checksum(ptr: *const u8, len: usize) -> bool {
    let mut sum = 0u8;
    for i in 0..len {
        sum = sum.wrapping_add(unsafe { core::ptr::read_volatile(ptr.add(i)) });
    }
    sum == 0
}

pub(crate) fn report(rsdp_address: u64) {
    let Some(hhdm) = crate::limine_hhdm() else {
        write_str("acpi: no HHDM\r\n");
        return;
    };
    // Limine's RSDP response is already a virtual pointer (normally in HHDM).
    let rsdp = rsdp_address as *const u8;
    if unsafe { core::slice::from_raw_parts(rsdp, 8) } != b"RSD PTR " || !checksum(rsdp, 20) {
        write_str("acpi: invalid RSDP\r\n");
        return;
    }
    let revision = unsafe { core::ptr::read_volatile(rsdp.add(15)) };
    let root_phys = if revision >= 2 {
        unsafe { core::ptr::read_unaligned(rsdp.add(24) as *const u64) }
    } else {
        unsafe { core::ptr::read_unaligned(rsdp.add(16) as *const u32) as u64 }
    };
    let root = (hhdm + root_phys) as *const Header;
    let sig = unsafe { core::slice::from_raw_parts(root as *const u8, 4) };
    let len = unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*root).length)) as usize };
    if (sig != b"XSDT" && sig != b"RSDT")
        || len < 36
        || len > 0x10000
        || !checksum(root as *const u8, len)
    {
        write_str("acpi: invalid root table\r\n");
        return;
    }
    let wide = sig == b"XSDT";
    let entry_size = if wide { 8 } else { 4 };
    let count = (len - 36) / entry_size;
    for i in 0..count {
        let p = root as *const u8;
        let phys = unsafe {
            if wide {
                core::ptr::read_unaligned(p.add(36 + i * 8) as *const u64)
            } else {
                core::ptr::read_unaligned(p.add(36 + i * 4) as *const u32) as u64
            }
        };
        let table = (hhdm + phys) as *const Header;
        if unsafe { core::slice::from_raw_parts(table as *const u8, 4) } != b"APIC" {
            continue;
        }
        let table_len =
            unsafe { core::ptr::read_unaligned(core::ptr::addr_of!((*table).length)) as usize };
        if table_len < 44 || table_len > 0x10000 || !checksum(table as *const u8, table_len) {
            write_str("acpi: invalid MADT\r\n");
            return;
        }
        let bytes = table as *const u8;
        let lapic = unsafe { core::ptr::read_unaligned(bytes.add(36) as *const u32) };
        write_str("acpi: MADT lapic=");
        write_hex(lapic as u64);
        write_str("\r\n");
        let mut off = 44;
        let mut ioapics = 0;
        let mut overrides = 0;
        while off + 2 <= table_len {
            let kind = unsafe { core::ptr::read_volatile(bytes.add(off)) };
            let size = unsafe { core::ptr::read_volatile(bytes.add(off + 1)) };
            if size < 2 || off + size as usize > table_len {
                break;
            }
            if kind == 1 && size >= 12 {
                let id = unsafe { core::ptr::read_volatile(bytes.add(off + 2)) };
                let addr = unsafe { core::ptr::read_unaligned(bytes.add(off + 4) as *const u32) };
                let gsi = unsafe { core::ptr::read_unaligned(bytes.add(off + 8) as *const u32) };
                write_str("acpi: IOAPIC id=");
                write_u64(id as u64);
                write_str(" addr=");
                write_hex(addr as u64);
                write_str(" gsi=");
                write_u64(gsi as u64);
                write_str("\r\n");
                ioapics += 1;
            }
            if kind == 2 && size >= 10 {
                overrides += 1;
            }
            off += size as usize;
        }
        write_str("acpi: MADT parsed ioapics=");
        write_u64(ioapics);
        write_str(" overrides=");
        write_u64(overrides);
        write_str(" (routing pending)\r\n");
        return;
    }
    write_str("acpi: MADT absent\r\n");
}
