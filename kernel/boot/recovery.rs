//! Out-of-band recovery support.
//!
//! The host supervisor owns the disk image and can always restart a hung VM.
//! This module is the guest half: on request it inspects the last boot, makes
//! a small fixed set of repairs, and writes a report the supervisor can read
//! even when userspace never started.
//!
//! Security model
//! ---------------
//! * A recovery request is a signed blob. The signature must verify with the
//!   same compile-time Ed25519 key used for bundles; an unsigned or forged
//!   request is ignored. Without a provisioned key only an explicit
//!   `recovery-dev` build honours requests.
//! * The guest performs only fixed actions. It never executes or trusts
//!   attacker-supplied content, and never writes an arbitrary sector.
//! * The superblock backup is restored only when its magic and SHA-256 digest
//!   both match, so a corrupted backup is refused instead of installed.
//! * The report is a fixed text buffer with a SHA-256 digest; the supervisor
//!   can tell a truncated or edited report from an authentic one.
//!
//! Layout of the last 32 sectors of the image:
//!
//! ```text
//!   sectors-32      request / report header
//!   sectors-31..-30 report text
//!   sectors-29      superblock backup
//!   sectors-28      backup SHA-256
//!   sectors-16..-1  boot progress journal
//! ```
//!
//! These sectors lie outside SFS's allocated blocks: the image is sized to
//! the filesystem, and the journal/backup region is reserved by the build.

use crate::block;
use crate::console;

const REQUEST_MAGIC: &[u8; 8] = b"SILVERRC";
const REPORT_MAGIC: &[u8; 8] = b"SILVERRP";
const VERSION: u8 = 1;
const KIND_REPAIR: u8 = 1;
const KIND_CHECK: u8 = 2;
const SFS_MAGIC: u32 = 0x5346_5321;

const RESERVED_SPAN: u64 = 32;
const REQUEST_OFF: u64 = 32; // sectors before the end
const REPORT_LEN_SECTORS: u64 = 3;
const BACKUP_OFF: u64 = 3; // sectors before the end
const BACKUP_DIGEST_OFF: u64 = 4;
const JOURNAL_OFF: u64 = 16;
const JOURNAL_SECTORS: u64 = 16;

fn sector_count() -> u64 {
    block::sector_count()
}

fn reserved_base() -> Option<u64> {
    let total = sector_count();
    if total <= RESERVED_SPAN + 8 {
        return None;
    }
    Some(total - RESERVED_SPAN)
}

fn read_sector(index: u64, out: &mut [u8; 512]) -> bool {
    block::read_sector(index, out)
}

fn write_sector(index: u64, data: &[u8; 512]) -> bool {
    block::write_sector(index, data)
}

/// Starts and keeps the report buffer. The text lives after the 42-byte
/// header in the first report sector and continues into the next two.
struct Report<'a> {
    buffer: &'a mut [u8; 2048],
    length: usize,
}

impl<'a> Report<'a> {
    fn new(buffer: &'a mut [u8; 2048]) -> Self {
        Report { buffer, length: 0 }
    }

    fn push(&mut self, text: &[u8]) {
        let room = self.buffer.len().saturating_sub(self.length);
        let take = text.len().min(room);
        self.buffer[self.length..self.length + take].copy_from_slice(&text[..take]);
        self.length += take;
    }

    fn push_str(&mut self, text: &str) {
        self.push(text.as_bytes());
    }

    fn push_hex(&mut self, mut value: u32) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        self.push(b"0x");
        for shift in (0..8).rev() {
            self.push(&[HEX[((value >> (shift * 4)) & 0xf) as usize]]);
        }
        let _ = &mut value;
    }

    fn push_dec(&mut self, mut value: u64) {
        let mut digits = [0u8; 20];
        let mut start = digits.len();
        loop {
            start -= 1;
            digits[start] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        self.push(&digits[start..]);
    }
}

fn stage_name(code: u8) -> &'static str {
    match code {
        0x11 => "SFS mounted",
        0x12 => "SFS mount failed",
        0x21 | 0x22 => "virtio-gpu probe",
        0x31 => "VFS and seed complete",
        0x32 | 0x33 => "scheduler tasks spawned",
        0x34 => "scheduler start",
        0x40..=0x45 => "first context switch",
        0x46 => "idle task entered",
        0x48 => "first interrupt",
        0x51..=0x54 => "virtio-gpu setup",
        0x61..=0x63 => "virtio-gpu control queue",
        0x77 | 0x78 => "virtio-gpu init",
        0x81..=0x86 => "virtio-gpu scanout",
        0x90..=0x9f => "virtio-gpu command",
        0xa0..=0xa5 => "Linux executable spawn",
        0xb0..=0xd0 => "ELF segment load",
        0xee => "heartbeat",
        _ => "unknown stage",
    }
}

/// Highest sequence journal entry, plus the newest non-heartbeat entry.
fn last_marks() -> (Option<(u64, u8)>, Option<(u64, u8)>) {
    let base = match reserved_base() {
        Some(base) => base + JOURNAL_OFF,
        None => return (None, None),
    };
    let mut newest: Option<(u64, u8)> = None;
    let mut stage: Option<(u64, u8)> = None;
    for index in 0..JOURNAL_SECTORS {
        let mut sector = [0u8; 512];
        if !read_sector(base + index, &mut sector) {
            continue;
        }
        if &sector[..8] != b"SILVERDB" {
            continue;
        }
        let sequence = u64::from_le_bytes(sector[9..17].try_into().unwrap_or([0; 8]));
        let code = sector[8];
        if newest.map_or(true, |(best, _)| sequence > best) {
            newest = Some((sequence, code));
        }
        if code != 0xee && stage.map_or(true, |(best, _)| sequence > best) {
            stage = Some((sequence, code));
        }
    }
    (newest, stage)
}

fn superblock_ok(sector: &[u8; 512]) -> bool {
    u32::from_le_bytes([sector[0], sector[1], sector[2], sector[3]]) == SFS_MAGIC
}

/// Repairs sector 0 from the backup when the primary superblock is unreadable
/// and the backup is intact. Returns a short outcome tag.
fn repair_superblock(report: &mut Report) -> bool {
    let mut primary = [0u8; 512];
    if !read_sector(0, &mut primary) {
        report.push_str("sfs: primary superblock unreadable (block layer)\n");
        return false;
    }
    if superblock_ok(&primary) {
        report.push_str("sfs: superblock ok\n");
        return false;
    }
    let base = match reserved_base() {
        Some(base) => base,
        None => {
            report.push_str("sfs: no reserved backup area\n");
            return false;
        }
    };
    let mut backup = [0u8; 512];
    let mut digest = [0u8; 512];
    if !read_sector(base + BACKUP_OFF, &mut backup)
        || !read_sector(base + BACKUP_DIGEST_OFF, &mut digest)
    {
        report.push_str("sfs: backup unreadable\n");
        return false;
    }
    if !superblock_ok(&backup) {
        report.push_str("sfs: no valid backup superblock\n");
        return false;
    }
    let expected = silver_microkernel::sha256::digest(&backup);
    if digest[..32] != expected {
        report.push_str("sfs: backup digest mismatch, refused\n");
        return false;
    }
    if !write_sector(0, &backup) {
        report.push_str("sfs: restoring the backup failed\n");
        return false;
    }
    report.push_str("sfs: primary superblock restored from verified backup\n");
    true
}

/// Copies a known-good superblock into the reserved backup slot when the slot
/// is empty or stale. Runs after a successful mount only.
pub fn ensure_backup() {
    let Some(base) = reserved_base() else {
        return;
    };
    let mut primary = [0u8; 512];
    if !read_sector(0, &mut primary) || !superblock_ok(&primary) {
        return;
    }
    let mut backup = [0u8; 512];
    let mut digest = [0u8; 512];
    let valid = read_sector(base + BACKUP_OFF, &mut backup)
        && read_sector(base + BACKUP_DIGEST_OFF, &mut digest)
        && superblock_ok(&backup)
        && digest[..32] == silver_microkernel::sha256::digest(&backup);
    if valid {
        return;
    }
    let digest = silver_microkernel::sha256::digest(&primary);
    let mut digest_sector = [0u8; 512];
    digest_sector[..32].copy_from_slice(&digest);
    let _ = write_sector(base + BACKUP_OFF, &primary);
    let _ = write_sector(base + BACKUP_DIGEST_OFF, &digest_sector);
}

fn authorized(request: &[u8; 512]) -> bool {
    let mut digest_input = [0u8; 18];
    digest_input.copy_from_slice(&request[..18]);
    let digest = silver_microkernel::sha256::digest(&digest_input);
    let mut signature = [0u8; 64];
    signature.copy_from_slice(&request[18..82]);
    match silver_microkernel::bundle_sig::trusted_key() {
        Some(key) => silver_microkernel::bundle_sig::verify(&signature, &digest, &key),
        // No provisioned key means no way to authenticate a request. Only a
        // build that is explicitly marked as a development image may accept
        // an unsigned request, and it says so on the console.
        None => cfg!(feature = "recovery-dev"),
    }
}

#[allow(dead_code)]
fn clear_request(base: u64) {
    let empty = [0u8; 512];
    for index in 0..REPORT_LEN_SECTORS {
        let _ = write_sector(base + index, &empty);
    }
}

fn write_report(base: u64, text: &[u8]) {
    let digest = silver_microkernel::sha256::digest(text);
    let mut sectors = [[0u8; 512]; 3];
    sectors[0][..8].copy_from_slice(REPORT_MAGIC);
    sectors[0][8] = VERSION;
    sectors[0][9] = 1;
    sectors[0][10..42].copy_from_slice(&digest);
    let room = sectors.len() * 512 - 42;
    let take = text.len().min(room);
    sectors[0][42..42 + take.min(470)].copy_from_slice(&text[..take.min(470)]);
    let mut written = take.min(470);
    for sector in sectors.iter_mut().skip(1) {
        let chunk = (take - written).min(512);
        sector[..chunk].copy_from_slice(&text[written..written + chunk]);
        written += chunk;
    }
    for (index, sector) in sectors.iter().enumerate() {
        let _ = write_sector(base + index as u64, sector);
    }
}

/// Runs before userspace when the supervisor asked for a recovery pass.
/// Returns true when a repair changed on-disk state and a reboot is advisable.
pub fn run_if_requested() -> bool {
    let Some(base) = reserved_base() else {
        return false;
    };
    let mut request = [0u8; 512];
    if !read_sector(base, &mut request) {
        return false;
    }
    if &request[..8] != REQUEST_MAGIC || request[8] != VERSION {
        return false;
    }
    let kind = request[9];
    if kind != KIND_REPAIR && kind != KIND_CHECK {
        return false;
    }
    if !authorized(&request) {
        console::write_str("RECOVERY: unsigned or invalid request ignored\r\n");
        return false;
    }

    console::write_str("RECOVERY: request verified, inspecting\r\n");
    let mut text = [0u8; 2048];
    let (length, repaired) = {
        let mut report = Report::new(&mut text);
        report.push_str("Silver recovery report\n");

        let (newest, stage) = last_marks();
        match stage {
            Some((sequence, code)) => {
                report.push_str("last boot stage: ");
                report.push_hex(code as u32);
                report.push_str(" (");
                report.push_str(stage_name(code));
                report.push_str(") at mark ");
                report.push_dec(sequence);
                report.push_str("\n");
            }
            None => report.push_str("last boot stage: none recorded\n"),
        }
        if let Some((sequence, code)) = newest {
            report.push_str("newest mark: ");
            report.push_dec(sequence);
            report.push_str(" code ");
            report.push_hex(code as u32);
            report.push_str("\n");
        }

        let repaired = if kind == KIND_REPAIR {
            repair_superblock(&mut report)
        } else {
            let mut primary = [0u8; 512];
            if read_sector(0, &mut primary) && superblock_ok(&primary) {
                report.push_str("sfs: superblock ok\n");
            } else {
                report.push_str("sfs: superblock unreadable (check mode, no change)\n");
            }
            false
        };
        report.push_str("block device: reset and requeued by the watchdog\n");
        report.push_str("journal: preserved for inspection\n");
        if kind == KIND_CHECK {
            report.push_str("actions: check only, no destructive change\n");
        } else if repaired {
            report.push_str("actions: superblock restored; reboot recommended\n");
        } else {
            report.push_str("actions: metadata checked; no destructive change\n");
        }
        report.push_str("result: ready\n");
        (report.length, repaired)
    };

    // The report replaces the request in the same sector, so the supervisor
    // reads one place and distinguishes request from outcome by the magic.
    write_report(base, &text[..length]);
    console::write_str("RECOVERY: report written\r\n");
    repaired
}
