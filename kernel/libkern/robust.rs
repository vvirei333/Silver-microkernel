//! Pure robust-futex rules shared by the kernel's Linux ABI.
//!
//! Linux's robust futex list lets a thread publish mutexes it owns; if the
//! thread dies without unlocking them, the kernel walks the list, marks each
//! owned futex `FUTEX_OWNER_DIED` and wakes a waiter. The user-visible layout
//! below is the AArch64 one (`struct robust_list_head`, 24 bytes).

/// Size of `struct robust_list_head` on AArch64 (two pointers + `long`).
pub const ROBUST_LIST_HEAD_LEN: u64 = 24;

/// Lower 30 bits of a futex word: the owning TID.
pub const FUTEX_TID_MASK: u32 = 0x3fff_ffff;
/// Set by the kernel when the owning thread exits while holding the futex.
pub const FUTEX_OWNER_DIED: u32 = 0x4000_0000;
/// Set by userspace when waiters may be sleeping on the futex.
pub const FUTEX_WAITERS: u32 = 0x8000_0000;

/// Computes the replacement futex word when `tid` dies, or `None` when the
/// word is not owned by that thread or is already marked owner-died.
///
/// Linux keeps only `FUTEX_WAITERS`, clears the TID field and sets
/// `FUTEX_OWNER_DIED`; the next waiter sees the flag and either acquires the
/// mutex or reports `EOWNERDEAD`.
pub const fn death_replacement(value: u32, tid: u32) -> Option<u32> {
    if value & FUTEX_TID_MASK != tid & FUTEX_TID_MASK {
        return None;
    }
    if value & FUTEX_OWNER_DIED != 0 {
        return None;
    }
    Some((value & FUTEX_WAITERS) | FUTEX_OWNER_DIED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn death_replacement_clears_tid_and_sets_owner_died() {
        let value = 0x8000_0055;
        assert_eq!(death_replacement(value, 0x55), Some(0xc000_0000));
    }

    #[test]
    fn death_replacement_preserves_waiters_only() {
        assert_eq!(death_replacement(0x55, 0x55), Some(FUTEX_OWNER_DIED));
    }

    #[test]
    fn death_replacement_ignores_other_or_already_dead_owner() {
        assert_eq!(death_replacement(0x8000_0055, 0x56), None);
        assert_eq!(death_replacement(0xc000_0055, 0x55), None);
    }
}
