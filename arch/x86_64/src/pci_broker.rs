//! Kernel-side ownership table for the x86 PCI inventory.
//!
//! The broker is intentionally narrow in this stage. It owns only metadata and
//! exclusive ownership state. A claim does not map a BAR, route an IRQ, or
//! authorize DMA. Those operations will be separate capabilities after the
//! device service and IOMMU paths exist.

use crate::pci::{PciDevice, MAX_PCI_DEVICES, PCI_DEVICES, PCI_DEVICE_COUNT};
use crate::serial::{putc, write_hex, write_str, write_u64};

const MAX_OWNERS: usize = MAX_PCI_DEVICES;
const CAP_CLAIM: u64 = 1 << 0;

#[derive(Clone, Copy)]
struct Ownership {
    bdf: u16,
    owner: u64,
    token: u64,
    rights: u64,
}

const EMPTY: Ownership = Ownership {
    bdf: 0xffff,
    owner: 0,
    token: 0,
    rights: 0,
};
static mut OWNERS: [Ownership; MAX_OWNERS] = [EMPTY; MAX_OWNERS];

fn token_for(bdf: u16, client: u64) -> u64 {
    // Stable within one boot, unguessable enough for this pre-IPC bootstrap;
    // the later capability table will replace this with kernel-issued handles.
    let mut x = 0x5349_4c56_4552_5043u64 ^ ((bdf as u64) << 17) ^ client;
    x ^= x >> 29;
    x = x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^ (x >> 31)
}

pub(crate) fn reset() {
    unsafe {
        for entry in OWNERS.iter_mut() {
            *entry = EMPTY;
        }
    }
}

pub(crate) fn claim(bdf: u16, client: u64) -> Option<u64> {
    if client == 0 {
        return None;
    }
    unsafe {
        for entry in OWNERS.iter_mut() {
            if entry.bdf == bdf {
                return if entry.owner == client {
                    Some(entry.token)
                } else {
                    None
                };
            }
        }
        let device_exists = PCI_DEVICES[..PCI_DEVICE_COUNT]
            .iter()
            .any(|device| device.bdf == bdf);
        if !device_exists {
            return None;
        }
        for entry in OWNERS.iter_mut() {
            if entry.bdf == 0xffff {
                let token = token_for(bdf, client);
                *entry = Ownership {
                    bdf,
                    owner: client,
                    token,
                    rights: CAP_CLAIM,
                };
                return Some(token);
            }
        }
    }
    None
}

pub(crate) fn release(bdf: u16, client: u64, token: u64) -> bool {
    unsafe {
        for entry in OWNERS.iter_mut() {
            if entry.bdf == bdf && entry.owner == client && entry.token == token {
                *entry = EMPTY;
                return true;
            }
        }
    }
    false
}

pub(crate) fn self_test() -> bool {
    let count = unsafe { PCI_DEVICE_COUNT };
    if count == 0 {
        write_str("pci-broker-test: no devices\r\n");
        return false;
    }
    let bdf = unsafe { PCI_DEVICES[0].bdf };
    let Some(token) = claim(bdf, 0x101) else {
        return false;
    };
    let same_owner_is_idempotent = claim(bdf, 0x101) == Some(token);
    let second_owner_denied = claim(bdf, 0x202).is_none();
    let wrong_token_denied = !release(bdf, 0x101, token ^ 1);
    let wrong_owner_denied = !release(bdf, 0x202, token);
    let first_release_ok = release(bdf, 0x101, token);
    let second_owner_can_claim = claim(bdf, 0x202).is_some();
    // Find the new owner's token through idempotent claim, then release it.
    let second_token = claim(bdf, 0x202);
    let second_release_ok = second_token.is_some_and(|value| release(bdf, 0x202, value));
    let ok = same_owner_is_idempotent
        && second_owner_denied
        && wrong_token_denied
        && wrong_owner_denied
        && first_release_ok
        && second_owner_can_claim
        && second_release_ok;
    write_str(if ok {
        "pci-broker-test: PASS\r\n"
    } else {
        "pci-broker-test: FAIL\r\n"
    });
    ok
}

fn owner_for(bdf: u16) -> Option<Ownership> {
    unsafe { OWNERS.iter().copied().find(|entry| entry.bdf == bdf) }
}

pub(crate) fn report() {
    let count = unsafe { PCI_DEVICE_COUNT };
    write_str("pci-broker: devices=");
    write_u64(count as u64);
    write_str(" ownership=exclusive config=read-only\r\n");
    for index in 0..count {
        let device: PciDevice = unsafe { PCI_DEVICES[index] };
        write_str("  bdf=");
        write_hex(device.bdf as u64);
        write_str(" vendor=");
        write_hex(device.vendor as u64);
        write_str(" device=");
        write_hex(device.device as u64);
        write_str(" bars=");
        write_u64(device.bar_count as u64);
        if let Some(owner) = owner_for(device.bdf) {
            write_str(" owner=");
            write_hex(owner.owner);
            write_str(" rights=");
            write_hex(owner.rights);
            write_str(" token=");
            write_hex(owner.token);
        } else {
            write_str(" owner=free");
        }
        putc(b'\r');
        putc(b'\n');
    }
}
